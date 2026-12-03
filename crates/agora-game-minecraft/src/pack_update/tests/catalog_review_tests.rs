use super::catalog_tests::{add, candidate, FakeSources};
use super::mismatch_tests::{offline_service, OfflineMigration};
use super::*;
use crate::pack_service::catalog::{ResolvedMod, ResolvedPack, Sources};
use crate::pack_install::PackManifest;
use crate::pack_planner::{Decision, PinMismatchChoice, ReviewChoices};
use crate::pack_service::{CatalogSelection, SourceMemberUpdate};
use sha2::Digest;
use std::sync::Arc;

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
    match service.plan_with_sources(
        "inst",
        PackOperation::Add(manifest),
        &NetworkFetcher,
        &FakeSources::default(),
    ) {
        Ok(review) => assert!(
            service.apply(&review).is_err(),
            "must not apply a member whose effective baseline is empty after optional selection"
        ),
        Err(error) => assert_eq!(error.code(), "ERR_PACK_EMPTY"),
    }
    assert!(read_state(&dir).members.is_empty());
}

#[test]
fn updating_catalog_member_to_only_unselected_optional_mods_must_fail_empty_update() {
    let (_root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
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
        member_id: first.member_id,
        release: Some("2".into()),
    }]);
    match service.plan_with_sources("inst", operation, &NetworkFetcher, &sources) {
        Ok(review) => assert!(
            service.apply(&review).is_err(),
            "must not wipe prior mods and write an empty baseline on update"
        ),
        Err(error) => assert_eq!(error.code(), "ERR_PACK_UPDATE_EMPTY"),
    }
    assert!(dir.join("mods/required.jar").is_file());
}

#[test]
fn updating_adapted_catalog_member_to_new_pins_must_not_skip_pin_mismatch_decision() {
    let (_root, ctx, dir) = fixture();
    let offline = Arc::new(OfflineMigration::default());
    let service = offline_service(&ctx, &offline);

    let v1 = FakeSources {
        release: "1",
        loader_version: "0.16.0",
        ..Default::default()
    };
    let review1 = service
        .plan_with_sources("inst", add(CatalogSelection::Latest), &NetworkFetcher, &v1)
        .unwrap();
    let review1 = service
        .replan(
            &review1,
            &ReviewChoices {
                pin_mismatch: Some(PinMismatchChoice::Adapt),
                ..Default::default()
            },
        )
        .unwrap();
    service.apply(&review1).unwrap();
    let member = read_state(&dir).members.remove(0);
    assert!(member.adapted_to.is_some());

    let v2 = FakeSources {
        release: "2",
        loader_version: "0.17.0",
        ..Default::default()
    };
    let operation = PackOperation::UpdateSources(vec![SourceMemberUpdate::Catalog {
        member_id: member.member_id,
        release: Some("2".into()),
    }]);
    let review2 = service
        .plan_with_sources("inst", operation, &NetworkFetcher, &v2)
        .unwrap();
    assert!(
        review2
            .preview()
            .decisions
            .iter()
            .any(|decision| matches!(decision, Decision::PackPinMismatch { .. })),
        "updating an adapted catalog member to new pins must ask migrate vs adapt again"
    );
}

#[test]
fn updating_adapted_manifest_member_with_new_pins_must_not_skip_pin_mismatch_decision() {
    let (root, ctx, dir) = fixture();
    let offline = Arc::new(OfflineMigration::default());
    let service = offline_service(&ctx, &offline);
    let mods = serde_json::json!([
        { "id": "required", "source": "modrinth", "status": "required" }
    ]);

    let m1 = manifest_with_mods(root.path(), "pack-v1.json", "0.16.0", mods.clone());
    let review1 = service
        .plan_with_sources(
            "inst",
            PackOperation::Add(m1),
            &NetworkFetcher,
            &FakeSources::default(),
        )
        .unwrap();
    let review1 = service
        .replan(
            &review1,
            &ReviewChoices {
                pin_mismatch: Some(PinMismatchChoice::Adapt),
                ..Default::default()
            },
        )
        .unwrap();
    service.apply(&review1).unwrap();
    let member = read_state(&dir).members.remove(0);
    assert!(member.adapted_to.is_some());

    let m2 = manifest_with_mods(root.path(), "pack-v2.json", "0.17.0", mods);
    let review2 = service
        .plan_with_sources(
            "inst",
            PackOperation::UpdateFromFile {
                member_id: member.member_id,
                archive: m2,
            },
            &NetworkFetcher,
            &FakeSources::default(),
        )
        .unwrap();
    assert!(
        review2
            .preview()
            .decisions
            .iter()
            .any(|decision| matches!(decision, Decision::PackPinMismatch { .. })),
        "updating an adapted manifest member to new pins must ask migrate vs adapt again"
    );
}

#[test]
fn catalog_stager_must_reject_non_jar_and_executable_mod_filenames() {
    let (_root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
    let mut bad = candidate("required", "1");
    bad.filename = "evil.bat".into();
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
    assert!(
        result.is_err(),
        "stager must refuse executable or non-.jar filenames in mods/"
    );
    assert!(!dir.join("mods/evil.bat").exists());
}

#[test]
fn catalog_stager_must_reject_duplicate_enabled_and_disabled_mod_paths() {
    let (_root, ctx, _dir) = fixture();
    let service = PackService::new(ctx);
    let mut first = candidate("first", "1");
    first.filename = "dup.jar".into();
    sha512_of_url(&mut first);
    let mut second = candidate("second", "1");
    second.filename = "dup.jar.disabled".into();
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
        "stager must reject a pack that lists both dup.jar and dup.jar.disabled"
    );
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
