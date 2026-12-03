use super::catalog_tests::{add, candidate, FakeSources};
use super::*;
use crate::pack_install::PackManifest;
use crate::pack_planner::{Decision, Issue, ReviewChoices};
use crate::pack_service::catalog::{ResolvedMod, ResolvedPack, Sources};
use crate::pack_service::{CatalogSelection, ReviewedPackPlan, SourceMemberUpdate};
use sha2::Digest;

struct OverrideCatalogSources {
    base: FakeSources,
    mods: Vec<ResolvedMod>,
}

impl Sources for OverrideCatalogSources {
    fn catalog(
        &self,
        id: &str,
        selection: &CatalogSelection,
        instance: &pack_state::PackPins,
    ) -> LauncherResult<ResolvedPack> {
        let mut pack = self.base.catalog(id, selection, instance)?;
        pack.mods = self
            .mods
            .iter()
            .map(|entry| ResolvedMod {
                id: entry.id.clone(),
                status: entry.status.clone(),
                candidate: entry.candidate.clone(),
            })
            .collect();
        Ok(pack)
    }

    fn manifest(&self, manifest: PackManifest) -> LauncherResult<ResolvedPack> {
        self.base.manifest(manifest)
    }

    fn fetch_mod(&self, url: &str) -> LauncherResult<Vec<u8>> {
        self.base.fetch_mod(url)
    }

    fn fetch_overrides(&self, url: &str) -> LauncherResult<Vec<u8>> {
        self.base.fetch_overrides(url)
    }
}

fn manifest_with_mods(
    root: &Path,
    filename: &str,
    loader_version: &str,
    mods: serde_json::Value,
) -> PathBuf {
    let manifest = serde_json::json!({
        "name": "Manifest Pack",
        "minecraft_version": "1.21",
        "loader": "fabric",
        "loader_version": loader_version,
        "mods": mods,
        "override_source": null,
    });
    let path = root.join(filename);
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    path
}

fn sha512_of_url(candidate: &mut crate::agora_pack_import::PackCandidate) {
    candidate.sha512 = Some(hex::encode(sha2::Sha512::digest(
        candidate.download_url.as_bytes(),
    )));
}

#[test]
fn optional_only_manifest_must_not_install_an_empty_member() {
    let (root, ctx, dir) = fixture();
    let manifest = manifest_with_mods(
        root.path(),
        "optional-only.json",
        "0.15.0",
        serde_json::json!([
            { "id": "optional", "source": "modrinth", "status": "optional" }
        ]),
    );
    let service = PackService::new(ctx);
    let review = service
        .plan_with_sources(
            "inst",
            PackOperation::Add(manifest),
            &NetworkFetcher,
            &FakeSources::default(),
        )
        .unwrap();
    assert_empty_selection(&review, "Manifest Pack", "optional");
    assert!(service.apply(&review).is_err());
    assert!(read_state(&dir).members.is_empty());

    let review = include_optional(&service, &review, "optional");
    service.apply(&review).unwrap();
    assert!(dir.join("mods/optional.jar").is_file());
    assert_eq!(read_state(&dir).members[0].baseline.len(), 1);
}

#[test]
fn updating_catalog_member_to_only_unselected_optional_mods_must_fail_empty_update() {
    let (_root, ctx, dir) = fixture();
    let service = PackService::new(ctx.clone());
    let review = service
        .plan_with_sources(
            "inst",
            add(CatalogSelection::Latest),
            &NetworkFetcher,
            &FakeSources::default(),
        )
        .unwrap();
    service.apply(&review).unwrap();
    let first = read_state(&dir).members.remove(0);
    let before = InstanceContents::read(&ctx, &dir);

    let mut opt = candidate("optional", "2");
    sha512_of_url(&mut opt);
    let sources = OverrideCatalogSources {
        base: FakeSources {
            release: "2",
            ..Default::default()
        },
        mods: vec![ResolvedMod {
            id: "optional".into(),
            status: "optional".into(),
            candidate: opt,
        }],
    };
    let operation = PackOperation::UpdateSources(vec![SourceMemberUpdate::Catalog {
        member_id: first.member_id.clone(),
        release: Some("2".into()),
    }]);
    let review = service
        .plan_with_sources("inst", operation, &NetworkFetcher, &sources)
        .unwrap();
    assert_empty_selection(&review, "Test Kit", "test-kit:optional");
    assert!(service.apply(&review).is_err());
    assert_eq!(InstanceContents::read(&ctx, &dir), before);

    let review = include_optional(&service, &review, "test-kit:optional");
    service.apply(&review).unwrap();
    let updated = read_state(&dir).members.remove(0);
    assert_eq!(updated.member_id, first.member_id);
    assert_eq!(updated.baseline.len(), 1);
    assert_eq!(updated.baseline[0].path, "mods/optional.jar");
    assert!(dir.join("mods/optional.jar").is_file());
}

fn assert_empty_selection(review: &ReviewedPackPlan, pack_name: &str, key: &str) {
    let plan = review.preview();
    assert!(!plan.applicable);
    assert!(plan.issues.iter().any(|issue| matches!(
        issue,
        Issue::NothingSelected { pack_name: name } if name == pack_name
    )));
    assert!(plan.decisions.iter().any(|decision| matches!(
        decision,
        Decision::PackMod { key: offered, selected: false, .. } if offered == key
    )));
}

fn include_optional(
    service: &PackService,
    review: &ReviewedPackPlan,
    key: &str,
) -> ReviewedPackPlan {
    let choices = ReviewChoices {
        pack_mods: [(key.to_owned(), true)].into(),
        ..Default::default()
    };
    let review = service.replan(review, &choices).unwrap();
    assert!(review.preview().applicable, "{:?}", review.preview().issues);
    review
}

#[test]
fn catalog_stager_must_reject_non_jar_and_executable_mod_filenames() {
    let (_root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
    for (filename, code) in [
        ("payload.zip", "ERR_PACK_UPDATE"),
        ("payload.bat", "ERR_SECURITY_VIOLATION"),
        ("payload.bat.disabled", "ERR_SECURITY_VIOLATION"),
    ] {
        let mut bad = candidate("required", "1");
        bad.filename = filename.into();
        sha512_of_url(&mut bad);
        let sources = OverrideCatalogSources {
            base: FakeSources::default(),
            mods: vec![ResolvedMod {
                id: "required".into(),
                status: "required".into(),
                candidate: bad,
            }],
        };
        let result = service.plan_with_sources(
            "inst",
            add(CatalogSelection::Latest),
            &NetworkFetcher,
            &sources,
        );
        assert_eq!(result.err().unwrap().code(), code, "{filename}");
        assert!(!dir.join("mods").join(filename).exists());
    }
}

#[test]
fn catalog_stager_must_reject_duplicate_enabled_and_disabled_mod_paths() {
    let (_root, ctx, _dir) = fixture();
    let service = PackService::new(ctx);
    let mut first = candidate("first", "1");
    first.filename = "dup.jar".into();
    sha512_of_url(&mut first);
    let mut second = candidate("second", "1");
    second.filename = "DUP.JAR.DISABLED".into();
    sha512_of_url(&mut second);
    let sources = OverrideCatalogSources {
        base: FakeSources::default(),
        mods: vec![
            ResolvedMod {
                id: "first".into(),
                status: "required".into(),
                candidate: first,
            },
            ResolvedMod {
                id: "second".into(),
                status: "required".into(),
                candidate: second,
            },
        ],
    };
    let result = service.plan_with_sources(
        "inst",
        add(CatalogSelection::Latest),
        &NetworkFetcher,
        &sources,
    );
    assert!(
        result.is_err(),
        "stager must reject a pack that lists both dup.jar and DUP.JAR.DISABLED"
    );
}

#[test]
fn catalog_stager_installs_curated_non_mod_content_in_its_own_folders() {
    let (_root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
    let kinds = [
        ("resourcepack", "resourcepacks"),
        ("shader", "shaderpacks"),
        ("datapack", "datapacks"),
    ];
    let sources = OverrideCatalogSources {
        base: FakeSources::default(),
        mods: kinds
            .iter()
            .map(|(kind, _)| {
                let mut artifact = candidate(kind, "1");
                artifact.filename = format!("{kind}.zip");
                artifact.content_type = (*kind).into();
                artifact.registry_id = Some((*kind).into());
                artifact.modrinth_id = None;
                sha512_of_url(&mut artifact);
                ResolvedMod {
                    id: (*kind).into(),
                    status: "required".into(),
                    candidate: artifact,
                }
            })
            .collect(),
    };
    let review = service
        .plan_with_sources(
            "inst",
            add(CatalogSelection::Latest),
            &NetworkFetcher,
            &sources,
        )
        .unwrap();
    service.apply(&review).unwrap();

    let state = read_state(&dir);
    let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
    for ((kind, folder), entries) in
        kinds
            .into_iter()
            .zip([manifest.resourcepacks, manifest.shaders, manifest.datapacks])
    {
        let path = format!("{folder}/{kind}.zip");
        assert!(dir.join(&path).is_file());
        assert!(state.members[0]
            .baseline
            .iter()
            .any(|file| file.path == path));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content_type, kind);
    }
}

#[test]
fn tier_manifest_parser_must_reject_agora_source_directly() {
    let json = r#"{
        "name": "Tier Manifest",
        "minecraft_version": "1.21",
        "loader": "fabric",
        "loader_version": "0.15.0",
        "mods": [
            { "id": "sodium", "source": "agora", "status": "required" }
        ]
    }"#;
    let parsed = crate::pack_install::parse_pack_manifest(json);
    assert!(
        parsed.is_err(),
        "parse_pack_manifest must reject source: \"agora\" in tier-1/2 manifests"
    );
}

struct PinnedCatalogSources {
    base: FakeSources,
    minecraft: &'static str,
    mods: Vec<ResolvedMod>,
}

impl Sources for PinnedCatalogSources {
    fn catalog(
        &self,
        id: &str,
        selection: &CatalogSelection,
        instance: &pack_state::PackPins,
    ) -> LauncherResult<ResolvedPack> {
        let mut pack = self.base.catalog(id, selection, instance)?;
        pack.pins.minecraft = Some(self.minecraft.into());
        pack.mods = self
            .mods
            .iter()
            .map(|entry| ResolvedMod {
                id: entry.id.clone(),
                status: entry.status.clone(),
                candidate: entry.candidate.clone(),
            })
            .collect();
        Ok(pack)
    }

    fn manifest(&self, manifest: PackManifest) -> LauncherResult<ResolvedPack> {
        self.base.manifest(manifest)
    }

    fn fetch_mod(&self, url: &str) -> LauncherResult<Vec<u8>> {
        self.base.fetch_mod(url)
    }

    fn fetch_overrides(&self, url: &str) -> LauncherResult<Vec<u8>> {
        self.base.fetch_overrides(url)
    }
}

struct MapFetcher(HashMap<String, Vec<u8>>);

impl PackFileFetcher for MapFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
        self.0
            .get(url)
            .cloned()
            .ok_or_else(|| format!("no fake bytes for {url}"))
    }
}

#[test]
fn adapting_to_all_unavailable_mods_must_not_apply_empty_member_or_wipe_update() {
    let (_root, ctx, dir) = fixture();
    let offline = std::sync::Arc::new(super::mismatch_tests::OfflineMigration::default());
    let service = super::mismatch_tests::offline_service(&ctx, &offline);

    let review = service
        .plan_with_sources(
            "inst",
            add(CatalogSelection::Latest),
            &NetworkFetcher,
            &FakeSources::default(),
        )
        .unwrap();
    service.apply(&review).unwrap();
    let first = read_state(&dir).members.remove(0);
    let before = InstanceContents::read(&ctx, &dir);

    let mut unavail = candidate("unavailable", "2");
    sha512_of_url(&mut unavail);
    let mut opt = candidate("optional", "2");
    sha512_of_url(&mut opt);
    let sources = PinnedCatalogSources {
        base: FakeSources {
            release: "2",
            ..Default::default()
        },
        minecraft: super::mismatch_tests::TARGET_MC,
        mods: vec![
            ResolvedMod {
                id: "unavailable".into(),
                status: "required".into(),
                candidate: unavail,
            },
            ResolvedMod {
                id: "optional".into(),
                status: "optional".into(),
                candidate: opt,
            },
        ],
    };
    let operation = PackOperation::UpdateSources(vec![SourceMemberUpdate::Catalog {
        member_id: first.member_id,
        release: Some("2".into()),
    }]);
    let review = service
        .plan_with_sources("inst", operation, &NetworkFetcher, &sources)
        .unwrap();
    let adapted = service
        .replan(
            &review,
            &ReviewChoices {
                pin_mismatch: Some(crate::pack_planner::PinMismatchChoice::Adapt),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        !adapted.preview().applicable,
        "an update whose only selected mods dropped during adaptation must not be applicable"
    );
    assert!(adapted.preview().issues.iter().any(|issue| matches!(
        issue,
        Issue::NothingSelected { pack_name } if pack_name == "Test Kit"
    )));
    assert!(
        service.apply(&adapted).is_err(),
        "applying an adapted update with zero surviving files must not wipe the member"
    );
    assert_eq!(InstanceContents::read(&ctx, &dir), before);
}

#[test]
fn catalog_stager_must_reject_jar_and_double_disabled_executable_in_non_mod_items() {
    let (_root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
    for (kind, folder, filename) in [
        ("resourcepack", "resourcepacks", "payload.jar"),
        ("shader", "shaderpacks", "payload.bat.disabled.disabled"),
        ("datapack", "datapacks", "payload.ps1.disabled.disabled"),
    ] {
        let mut bad = candidate("bad", "1");
        bad.content_type = kind.into();
        bad.filename = filename.into();
        bad.registry_id = Some("bad".into());
        bad.modrinth_id = None;
        sha512_of_url(&mut bad);
        let sources = OverrideCatalogSources {
            base: FakeSources::default(),
            mods: vec![ResolvedMod {
                id: "bad".into(),
                status: "required".into(),
                candidate: bad,
            }],
        };
        let result = service.plan_with_sources(
            "inst",
            add(CatalogSelection::Latest),
            &NetworkFetcher,
            &sources,
        );
        assert!(
            result.is_err(),
            "catalog stager must reject {kind} named '{filename}'"
        );
        assert!(!dir.join(folder).join(filename).exists());
    }
}

#[test]
fn stage_pack_must_refuse_disabled_executables_and_jars_outside_mods_overrides() {
    let tmp = TempDir::new().unwrap();
    let payload = b"MZ".to_vec();
    let (sha1, sha512) = (
        super::super::sha1_hex(&payload),
        super::super::sha512_hex(&payload),
    );
    let url = "https://cdn.modrinth.com/x/run.bat.disabled";
    let cases = [
        (
            "indexed disabled batch",
            vec![(
                "mods/run.bat.disabled",
                sha1.as_str(),
                sha512.as_str(),
                r#"["https://cdn.modrinth.com/x/run.bat.disabled"]"#,
            )],
            vec![],
        ),
        (
            "override disabled ps1",
            vec![],
            vec![("overrides/config/run.ps1.disabled", b"x".as_slice())],
        ),
        (
            "override jar outside mods",
            vec![],
            vec![("overrides/config/evil.jar", b"jar".as_slice())],
        ),
    ];
    let fetcher = MapFetcher(HashMap::from([(url.to_string(), payload)]));
    for (label, files, overrides) in cases {
        let mrpack = super::super::build_mrpack(tmp.path(), label, files, overrides);
        let staged = tmp
            .path()
            .join(format!("staged-{}", label.replace(' ', "-")));
        let result = stage_pack(&mrpack, &staged, &fetcher);
        assert!(result.is_err(), "stage_pack must refuse {label}");
    }
}

#[test]
fn planner_must_recognize_uppercase_disabled_player_file_and_ask_before_overwriting() {
    let (_root, ctx, dir) = fixture();
    let player_bytes = b"player resourcepack";
    write(&dir, "resourcepacks/pack.zip.DISABLED", player_bytes);

    let mut artifact = candidate("pack", "1");
    artifact.content_type = "resourcepack".into();
    artifact.filename = "pack.zip".into();
    artifact.registry_id = Some("pack".into());
    artifact.modrinth_id = None;
    sha512_of_url(&mut artifact);
    let sources = OverrideCatalogSources {
        base: FakeSources::default(),
        mods: vec![ResolvedMod {
            id: "pack".into(),
            status: "required".into(),
            candidate: artifact,
        }],
    };
    let service = PackService::new(ctx);
    let review = service
        .plan_with_sources(
            "inst",
            add(CatalogSelection::Latest),
            &NetworkFetcher,
            &sources,
        )
        .unwrap();
    let player_hash = sha2_256_hex(player_bytes);
    assert!(
        review.preview().decisions.iter().any(|decision| matches!(
            decision,
            Decision::PathCollision { path, default: Some(version), .. }
            if path == "resourcepacks/pack.zip" && version.sha256 == player_hash
        )),
        "planner must raise a per-file PathCollision defaulting to the player's .DISABLED file: {:?}",
        review.preview().decisions
    );
}

#[test]
fn catalog_stager_must_reject_disabled_twin_between_manifest_item_and_overrides() {
    let (_root, ctx, _dir) = fixture();
    let override_zip = super::catalog_tests::zip("overrides/resourcepacks/pack.zip.disabled");
    let mut artifact = candidate("pack", "1");
    artifact.content_type = "resourcepack".into();
    artifact.filename = "pack.zip".into();
    artifact.registry_id = Some("pack".into());
    artifact.modrinth_id = None;
    sha512_of_url(&mut artifact);
    let sources = OverrideCatalogSources {
        base: FakeSources {
            override_data: Some((sha2_256_hex(&override_zip), override_zip)),
            ..Default::default()
        },
        mods: vec![ResolvedMod {
            id: "pack".into(),
            status: "required".into(),
            candidate: artifact,
        }],
    };
    let service = PackService::new(ctx);
    let result = service.plan_with_sources(
        "inst",
        add(CatalogSelection::Latest),
        &NetworkFetcher,
        &sources,
    );
    let error = result
        .err()
        .expect("stager must reject a twin split across pack items and overrides");
    assert!(error
        .to_string()
        .contains("resourcepacks/pack.zip' more than once"));
}
