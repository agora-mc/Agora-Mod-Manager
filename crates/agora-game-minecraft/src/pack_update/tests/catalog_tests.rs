use super::*;
use crate::agora_pack_import::PackCandidate;
use crate::pack_install::{OverrideSource, PackManifest};
use crate::pack_service::catalog::{ResolvedMod, ResolvedPack, Sources};
use crate::pack_service::{CatalogSelection, SourceMemberUpdate, CATALOG_PROVIDER};
use sha2::Digest;

pub(super) struct FakeSources {
    pub(super) release: &'static str,
    pub(super) loader_version: &'static str,
    pub(super) override_data: Option<(String, Vec<u8>)>,
    pub(super) wrong_mod_hash: bool,
}

impl Default for FakeSources {
    fn default() -> Self {
        Self {
            release: "1",
            loader_version: "0.15.0",
            override_data: None,
            wrong_mod_hash: false,
        }
    }
}

impl Sources for FakeSources {
    fn catalog(
        &self,
        id: &str,
        selection: &CatalogSelection,
        _instance: &pack_state::PackPins,
    ) -> LauncherResult<ResolvedPack> {
        assert_eq!(id, "test-kit");
        let release = match selection {
            CatalogSelection::Latest | CatalogSelection::LatestRelease => {
                Some(self.release.to_owned())
            }
            CatalogSelection::Release(release) => Some(release.clone()),
            CatalogSelection::Recipe => None,
        };
        let version = release.as_deref().unwrap_or(self.release);
        let mut required = candidate("required", version);
        required.sha512 = Some(hex::encode(sha2::Sha512::digest(
            required.download_url.as_bytes(),
        )));
        Ok(ResolvedPack {
            name: "Test Kit".into(),
            pins: pack_state::PackPins {
                minecraft: Some("1.21".into()),
                loader: Some("fabric".into()),
                loader_version: Some(self.loader_version.into()),
            },
            release,
            kit: true,
            mods: vec![
                ResolvedMod {
                    id: "required".into(),
                    status: "required".into(),
                    candidate: required,
                },
                ResolvedMod {
                    id: "recommended".into(),
                    status: "recommended".into(),
                    candidate: candidate("recommended", "1"),
                },
                ResolvedMod {
                    id: "optional".into(),
                    status: "optional".into(),
                    candidate: candidate("optional", "1"),
                },
            ],
            overrides: self.override_data.as_ref().map(|(hash, _)| overrides(hash)),
            warnings: Vec::new(),
        })
    }

    fn manifest(&self, manifest: PackManifest) -> LauncherResult<ResolvedPack> {
        assert!(manifest.mods.iter().all(|entry| entry.source == "modrinth"));
        let mods = manifest
            .mods
            .into_iter()
            .map(|entry| {
                let mut candidate = candidate(&entry.id, entry.version.as_deref().unwrap_or("1"));
                if self.wrong_mod_hash {
                    candidate.sha512 = Some("0".repeat(128));
                }
                ResolvedMod {
                    id: entry.id,
                    status: entry.status,
                    candidate,
                }
            })
            .collect();
        Ok(ResolvedPack {
            name: manifest.name,
            pins: pack_state::PackPins {
                minecraft: Some(manifest.minecraft_version),
                loader: Some(manifest.loader),
                loader_version: Some(manifest.loader_version),
            },
            release: None,
            kit: false,
            mods,
            overrides: manifest.override_source,
            warnings: Vec::new(),
        })
    }

    fn fetch_mod(&self, url: &str) -> LauncherResult<Vec<u8>> {
        Ok(url.as_bytes().to_vec())
    }

    fn fetch_overrides(&self, _url: &str) -> LauncherResult<Vec<u8>> {
        Ok(self.override_data.as_ref().unwrap().1.clone())
    }
}

pub(super) fn candidate(id: &str, version: &str) -> PackCandidate {
    let url = format!("https://cdn.modrinth.com/{id}/{version}.jar");
    PackCandidate {
        version: version.into(),
        filename: format!("{id}.jar"),
        sha1: Some(crate::hash::sha1_hex(url.as_bytes())),
        sha512: None,
        download_url: url,
        expected_sha256: None,
        curator_pin: None,
        content_type: "mod".into(),
        registry_id: None,
        modrinth_id: Some(id.into()),
        source: "modrinth_raw".into(),
    }
}

pub(super) fn overrides(hash: &str) -> OverrideSource {
    OverrideSource {
        source_type: "github_release".into(),
        identifier: "owner/repo".into(),
        release_tag: "1".into(),
        asset_name: "overrides.zip".into(),
        sha256: Some(hash.into()),
    }
}

pub(super) fn zip(path: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    writer
        .start_file(path, zip::write::SimpleFileOptions::default())
        .unwrap();
    writer.write_all(b"pack value").unwrap();
    writer.finish().unwrap().into_inner()
}

pub(super) fn tier_manifest(root: &Path, overrides: Option<OverrideSource>) -> PathBuf {
    let manifest = serde_json::json!({
        "name": "Manifest Pack", "minecraft_version": "1.21", "loader": "fabric", "loader_version": "0.15.0",
        "mods": [
            { "id": "required", "source": "modrinth", "status": "required" },
            { "id": "optional", "source": "modrinth", "status": "optional" }
        ],
        "override_source": overrides,
    });
    let path = root.join("pack.json");
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    path
}

pub(super) fn add(selection: CatalogSelection) -> PackOperation {
    PackOperation::AddCatalog {
        id: "test-kit".into(),
        selection,
    }
}

#[test]
fn catalog_kit_add_remove_restores_personal_mod_and_config() {
    let (_root, ctx, dir) = fixture();
    fs::remove_file(dir.join(pack_state::FILE_NAME)).unwrap();
    install_personal_mod(&dir, JAR, b"personal jar");
    write(&dir, CONFIG, b"player edit");
    let initial = InstanceContents::read(&ctx, &dir);
    let data = zip(CONFIG);
    let sources = FakeSources {
        override_data: Some((sha2_256_hex(&data), data)),
        ..Default::default()
    };
    let service = PackService::new(ctx.clone());
    let review = service
        .plan_with_sources(
            "inst",
            add(CatalogSelection::Latest),
            &NetworkFetcher,
            &sources,
        )
        .unwrap();
    assert_eq!(InstanceContents::read(&ctx, &dir), initial);
    let mut choices = ReviewChoices::default();
    choices
        .files
        .insert(CONFIG.into(), Some(sha2_256_hex(b"pack value")));
    let review = service.replan(&review, &choices).unwrap();
    service.apply(&review).unwrap();
    let member = read_state(&dir).members.remove(0);
    assert!(member.kit);
    assert_eq!(member.source.provider, CATALOG_PROVIDER);
    assert_eq!(member.source.project.as_deref(), Some("test-kit"));
    assert!(member
        .baseline
        .iter()
        .any(|file| file.project.as_deref() == Some("required")));
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"pack value");
    assert!(dir.join("mods/recommended.jar").is_file());
    assert!(!dir.join("mods/optional.jar").exists());
    apply(&service, PackOperation::Remove(member.member_id));
    assert_eq!(InstanceContents::read(&ctx, &dir), initial);
}

#[test]
fn manifest_hash_mismatch_and_bad_overrides_leave_the_instance_unchanged() {
    let (root, ctx, dir) = fixture();
    let initial = InstanceContents::read(&ctx, &dir);
    let manifest = tier_manifest(root.path(), None);
    let service = PackService::new(ctx.clone());
    let sources = FakeSources {
        wrong_mod_hash: true,
        ..Default::default()
    };
    let result = service.plan_with_sources(
        "inst",
        PackOperation::Add(manifest),
        &NetworkFetcher,
        &sources,
    );
    assert_eq!(result.err().unwrap().code(), "ERR_HASH_MISMATCH");
    assert_eq!(InstanceContents::read(&ctx, &dir), initial);
    let escaping = zip("../escape.toml");
    for (hash, data, expected) in [
        ("0".repeat(64), zip(CONFIG), "ERR_PACK_UPDATE"),
        (sha2_256_hex(&escaping), escaping, "ERR_ZIP_SLIP"),
    ] {
        let manifest = tier_manifest(root.path(), Some(overrides(&hash)));
        let sources = FakeSources {
            override_data: Some((hash, data)),
            ..Default::default()
        };
        let result = service.plan_with_sources(
            "inst",
            PackOperation::Add(manifest),
            &NetworkFetcher,
            &sources,
        );
        let error = result.err().unwrap();
        assert_eq!(error.code(), expected, "{error}");
        if expected == "ERR_PACK_UPDATE" {
            assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
        }
        assert_eq!(InstanceContents::read(&ctx, &dir), initial);
    }
}

#[test]
fn a_verified_tier_two_manifest_is_a_local_member() {
    let (root, ctx, dir) = fixture();
    let data = zip(CONFIG);
    let hash = sha2_256_hex(&data);
    let archive = tier_manifest(root.path(), Some(overrides(&hash)));
    let service = PackService::new(ctx);
    let sources = FakeSources {
        override_data: Some((hash, data)),
        ..Default::default()
    };
    let review = service
        .plan_with_sources(
            "inst",
            PackOperation::Add(archive.clone()),
            &NetworkFetcher,
            &sources,
        )
        .unwrap();
    service.apply(&review).unwrap();
    let member = read_state(&dir).members.remove(0);
    assert_eq!(member.role, pack_state::PackRole::Merged);
    assert_eq!(member.source.provider, "local_file");
    assert!(member.source.project.is_none());
    assert_eq!(
        member.revision.archive_sha256,
        Some(helpers::hash_file_sha256(&archive).unwrap())
    );
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"pack value");
    assert!(!dir.join("mods/optional.jar").exists());
    assert!(
        service
            .plan("inst", PackOperation::Add(archive))
            .unwrap()
            .preview()
            .already_installed
    );
}

#[test]
fn catalog_review_can_choose_optional_mods_and_decline_recommendations() {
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
    let mut choices = ReviewChoices::default();
    for decision in &review.preview().decisions {
        if let Decision::PackMod {
            key,
            mod_id,
            default,
            ..
        } = decision
        {
            assert_eq!(*default, mod_id == "recommended");
            choices.pack_mods.insert(key.clone(), !*default);
        }
    }
    assert_eq!(choices.pack_mods.len(), 2);
    let review = service.replan(&review, &choices).unwrap();
    service.apply(&review).unwrap();
    assert!(dir.join("mods/optional.jar").is_file());
    assert!(!dir.join("mods/recommended.jar").exists());
}

#[test]
fn catalog_runtime_mismatch_uses_the_migrate_adapt_question() {
    let (_root, ctx, _dir) = fixture();
    let service = PackService::new(ctx);
    let sources = FakeSources {
        loader_version: "0.16.0",
        ..Default::default()
    };
    let review = service
        .plan_with_sources(
            "inst",
            add(CatalogSelection::Latest),
            &NetworkFetcher,
            &sources,
        )
        .unwrap();
    assert!(review.preview().decisions.iter().any(|decision| matches!(
        decision,
        Decision::PackPinMismatch {
            migrate_unavailable: None,
            selected: None,
            ..
        }
    )));
    assert!(service.apply(&review).is_err());
}

#[test]
fn catalog_updates_release_and_recipe_members_through_the_source_update_path() {
    for (initial, selected, expected) in [
        (CatalogSelection::Latest, None, "2"),
        (CatalogSelection::Recipe, None, "recipe"),
        (CatalogSelection::Recipe, Some("3"), "3"),
    ] {
        let (_root, ctx, dir) = fixture();
        let service = PackService::new(ctx);
        let review = service
            .plan_with_sources(
                "inst",
                add(initial),
                &NetworkFetcher,
                &FakeSources::default(),
            )
            .unwrap();
        service.apply(&review).unwrap();
        let first = read_state(&dir).members.remove(0);
        let source = FakeSources {
            release: "2",
            ..Default::default()
        };
        let operation = PackOperation::UpdateSources(vec![SourceMemberUpdate::Catalog {
            member_id: first.member_id.clone(),
            release: selected.map(str::to_owned),
        }]);
        let review = service
            .plan_with_sources("inst", operation, &NetworkFetcher, &source)
            .unwrap();
        service.apply(&review).unwrap();
        let updated = read_state(&dir).members.remove(0);
        assert_eq!(updated.member_id, first.member_id);
        assert_eq!(updated.revision.version_number.as_deref(), Some(expected));
        assert_ne!(updated.revision, first.revision);
        assert_eq!(
            fs::read(dir.join("mods/required.jar")).unwrap(),
            candidate("required", selected.unwrap_or("2"))
                .download_url
                .as_bytes()
        );
    }
}
