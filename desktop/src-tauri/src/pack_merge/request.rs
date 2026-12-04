use super::*;
use agora_core::providers::ProviderRegistry;

pub(super) async fn plan_request(
    ctx: &Ctx,
    instance_id: &str,
    request: PackPlanRequest,
    service: &PackService,
    registry: impl FnOnce() -> LauncherResult<ProviderRegistry>,
) -> LauncherResult<ReviewedPackPlan> {
    match request.operation.into_plan_request() {
        PlanRequest::Operation(operation) => {
            plan_operation(
                ctx,
                instance_id.into(),
                operation,
                request.allow_while_running,
            )
            .await
        }
        PlanRequest::ProviderAdd(release) => {
            service
                .plan_provider_add(instance_id, &registry()?, release)
                .await
        }
        PlanRequest::CatalogAdd {
            id,
            selection,
            accept_changed,
            allow_unverified,
        } => {
            service
                .plan_catalog_add(
                    instance_id,
                    &registry()?,
                    &id,
                    selection,
                    accept_changed,
                    allow_unverified,
                )
                .await
        }
        PlanRequest::SourceUpdate {
            members,
            allow_unverified,
            release,
        } => {
            service
                .plan_source_update(
                    instance_id,
                    &registry()?,
                    &members,
                    allow_unverified,
                    release,
                )
                .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_add_provider_modrinth_request_reviews_archive_files_and_release() {
        use agora_core::providers::{
            ContentProvider, ProviderDescriptor, ProviderOrigin, ProviderPage,
        };
        use agora_game_api::GameHost;
        use agora_game_minecraft::pack_update::PackFileFetcher;
        use agora_plugin_api::provider::{
            FileHashes, InstallPlan, PackArchivePlan, PlannedDownload, ProjectDetail, ProviderSort,
            ResolveRequest, SearchRequest, VersionsRequest, VersionsResponse,
        };
        use sha2::{Digest, Sha512};
        use std::io::{Cursor, Write};

        const URL: &str = "https://cdn.modrinth.com/data/8Z8Pq6jV/versions/39RuHh5P/fo.mrpack";

        struct FakeModrinthPack(PlannedDownload);
        struct FakeFetcher(Vec<u8>);

        impl PackFileFetcher for FakeFetcher {
            fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
                assert_eq!(url, URL);
                Ok(self.0.clone())
            }
        }

        #[async_trait::async_trait]
        impl ContentProvider for FakeModrinthPack {
            fn descriptor(&self) -> ProviderDescriptor {
                ProviderDescriptor {
                    id: "modrinth".into(),
                    title: "Modrinth".into(),
                    description: None,
                    origin: ProviderOrigin::Official,
                    content_types: vec!["pack".into()],
                    filters: vec![],
                    sorts: vec![ProviderSort::Relevance],
                    paginates: true,
                    ranking: Default::default(),
                    download_hosts: vec!["cdn.modrinth.com".into()],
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

            async fn resolve(&self, request: ResolveRequest) -> LauncherResult<InstallPlan> {
                assert_eq!(request.project_id, "8Z8Pq6jV");
                assert_eq!(request.version_id.as_deref(), Some("39RuHh5P"));
                Ok(InstallPlan::PackArchive(PackArchivePlan {
                    name: Some("Fabulously Optimized".into()),
                    version_id: "39RuHh5P".into(),
                    version_number: Some("6.0.0".into()),
                    format: "mrpack".into(),
                    archive: self.0.clone(),
                }))
            }
        }

        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        archive.start_file("modrinth.index.json", options).unwrap();
        serde_json::to_writer(
            &mut archive,
            &serde_json::json!({
                "name": "Fabulously Optimized",
                "versionId": "pack-internal-version",
                "files": [],
                "dependencies": { "minecraft": "1.21", "fabric-loader": "0.15.0" }
            }),
        )
        .unwrap();
        archive
            .start_file("overrides/config/pack.toml", options)
            .unwrap();
        archive.write_all(b"fo = 1").unwrap();
        let bytes = archive.finish().unwrap().into_inner();
        let provider = FakeModrinthPack(PlannedDownload {
            url: URL.into(),
            filename: "fo.mrpack".into(),
            size: Some(bytes.len() as u64),
            hashes: FileHashes {
                sha512: Some(format!("{:x}", Sha512::digest(&bytes))),
                ..Default::default()
            },
        });

        let root = tempfile::tempdir().unwrap();
        let ctx = agora_game_minecraft::testing_context(root.path().into());
        agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        let dir = ctx.paths.instance_dir("inst").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("instance_manifest.json"),
            serde_json::to_vec(&agora_core::models::InstanceManifest {
                manifest_version: agora_core::models::CURRENT_MANIFEST_VERSION,
                game_data: Default::default(),
                instance_id: "inst".into(),
                name: "inst".into(),
                created_from_pack: None,
                pack_origin: None,
                minecraft_version: "1.21".into(),
                loader: "fabric".into(),
                loader_version: "0.15.0".into(),
                is_locked: false,
                mods: vec![],
                resourcepacks: vec![],
                shaders: vec![],
                datapacks: vec![],
                worlds: vec![],
                user_preferences: serde_json::json!({}),
            })
            .unwrap(),
        )
        .unwrap();

        let request: PackPlanRequest = serde_json::from_value(serde_json::json!({
            "operation": {
                "kind": "addProvider",
                "provider": "modrinth",
                "project": "8Z8Pq6jV",
                "version": "39RuHh5P"
            }
        }))
        .expect("frontend addProvider shape");
        let service = request
            .service(&ctx)
            .with_file_fetcher(Arc::new(FakeFetcher(bytes)));
        let reviewed = plan_request(&ctx, "inst", request, &service, || {
            Ok(ProviderRegistry::from_providers(vec![Arc::new(provider)]))
        })
        .await
        .expect("addProvider reached the archive planner");
        let preview = serde_json::to_value(plan_view(&reviewed)).unwrap();
        assert_eq!(preview["applicable"], true);
        assert_eq!(
            preview["packs"],
            serde_json::json!([
                {"name": "Fabulously Optimized", "version": "6.0.0"}
            ])
        );
        assert!(preview["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|change| { change["path"] == "config/pack.toml" && change["change"] == "added" }));
        drop(reviewed);
    }
}
