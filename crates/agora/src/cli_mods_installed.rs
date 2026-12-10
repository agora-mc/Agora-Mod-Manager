//! What a successful `mod install` says: the mod the player asked for, then the dependencies it
//! brought. Kept beside cli_mods.rs, which is at its adapter line budget.

/// The mod the player asked for with its version, and the dependencies the
/// same install brought along.
///
/// `files_to_add` is in plan order, so its first entry is not necessarily what
/// the player asked for. The requested mod is the file added for the
/// operation's own artifact; a leftover plan names it as the one file that is
/// not a dependency.
pub(super) struct InstalledSummary {
    pub(super) filename: String,
    pub(super) version: String,
    pub(super) dependencies: Vec<String>,
}

pub(super) fn installed_summary(
    plan: &agora_game_minecraft::install_pipeline::ResolvedInstallPlan,
    requested_version: &str,
    requested_project: &str,
) -> InstalledSummary {
    use agora_game_minecraft::install_pipeline::{ResolvedArtifact, ResolvedOperation};

    let requested_artifact = match &plan.operation {
        ResolvedOperation::Install { artifact } => Some(artifact),
        ResolvedOperation::Update { new_artifact, .. } => Some(new_artifact),
        _ => None,
    };
    let artifact_item_id = |artifact: &ResolvedArtifact| match artifact {
        ResolvedArtifact::Download(download) => download.item_id.clone(),
        ResolvedArtifact::LocalFile(local) => local.item_id.clone(),
    };
    let requested_item_id = requested_artifact.map(artifact_item_id);
    let requested_file = plan
        .files_to_add
        .iter()
        .find(|file| {
            requested_item_id
                .as_deref()
                .is_some_and(|id| artifact_item_id(&file.artifact) == id)
        })
        .or_else(|| {
            plan.files_to_add
                .iter()
                .find(|file| !file.installed_as_dependency)
        })
        .or_else(|| plan.files_to_add.first());

    let version = match requested_artifact {
        Some(ResolvedArtifact::Download(_)) => requested_file
            .and_then(|file| match &file.artifact {
                ResolvedArtifact::Download(download) => download
                    .metadata
                    .version
                    .clone()
                    .filter(|version| !version.is_empty())
                    .or_else(|| {
                        Some(download.version_id.clone())
                            .filter(|version_id| !version_id.is_empty())
                    }),
                ResolvedArtifact::LocalFile(_) => None,
            })
            .unwrap_or_else(|| requested_version.to_string()),
        Some(ResolvedArtifact::LocalFile(_)) => "local".to_string(),
        None => requested_version.to_string(),
    };

    InstalledSummary {
        filename: requested_file
            .map(|file| file.target_filename.clone())
            .unwrap_or_else(|| requested_project.to_string()),
        version,
        dependencies: plan
            .files_to_add
            .iter()
            .filter(|file| file.installed_as_dependency)
            .map(|file| file.target_filename.clone())
            .collect(),
    }
}

/// The two lines a successful `mod install` prints, the second only when the
/// install also added dependencies.
pub(crate) fn installed_message_lines(
    plan: &agora_game_minecraft::install_pipeline::ResolvedInstallPlan,
    requested_version: &str,
    requested_project: &str,
) -> Vec<String> {
    let summary = installed_summary(plan, requested_version, requested_project);
    let mut lines = vec![format!(
        "Installed {} ({})",
        summary.filename, summary.version
    )];
    if !summary.dependencies.is_empty() {
        lines.push(format!(
            "Also installed {} {}: {}",
            summary.dependencies.len(),
            if summary.dependencies.len() == 1 {
                "dependency"
            } else {
                "dependencies"
            },
            summary.dependencies.join(", ")
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    use agora_game_minecraft::install_pipeline::{
        ArtifactMetadata, ArtifactSource, DiskSpaceEstimate, HashSpec, InstallAction,
        InstallIntent, OptionalDepsPolicy, PlanOverrides, RequestSource, ResolvedArtifact,
        ResolvedDownload, ResolvedInstallPlan, ResolvedOperation, SnapshotPlan, SourceType,
    };

    fn todo_placeholder_intent() -> InstallIntent {
        InstallIntent {
            action: InstallAction::Install {
                source_type: SourceType::Modrinth,
                item_id: "test".into(),
                candidate_version: None,
            },
            target_instance: "test".into(),
            optional_deps: OptionalDepsPolicy::ExcludeAll,
            requested_by: RequestSource::CLI,
            overrides: PlanOverrides::default(),
        }
    }

    // --- installed_message_lines: what a successful install says ---

    fn planned_download(
        item_id: &str,
        version_id: &str,
        display_version: &str,
        filename: &str,
        installed_as_dependency: bool,
    ) -> (
        agora_game_minecraft::install_pipeline::FileAdd,
        ResolvedArtifact,
    ) {
        let artifact = ResolvedArtifact::Download(ResolvedDownload {
            item_id: item_id.into(),
            version_id: version_id.into(),
            filename: filename.into(),
            source: ArtifactSource::Download {
                url: format!("https://cdn.modrinth.com/{filename}"),
            },
            hashes: HashSpec {
                values: vec![],
                ..Default::default()
            },
            size: 0,
            metadata: ArtifactMetadata {
                provider: None,
                source_type: SourceType::Modrinth,
                registry_id: None,
                modrinth_id: Some(item_id.into()),
                content_type: "mod".into(),
                version: Some(display_version.into()),
                download_strategy: None,
                pinned_host: None,
            },
        });
        let file = agora_game_minecraft::install_pipeline::FileAdd {
            target_filename: filename.into(),
            staging_filename: filename.into(),
            artifact: artifact.clone(),
            hashes: HashSpec {
                values: vec![],
                ..Default::default()
            },
            size: 0,
            installed_as_dependency,
            replaces_missing_file: false,
        };
        (file, artifact)
    }

    #[test]
    fn install_message_names_the_requested_mod_and_the_dependencies_it_brought() {
        // `agora mod install modmenu <instance> --source modrinth -v xhN1IvHi`
        // installs Mod Menu and two dependencies; the plan lists Fabric API's
        // file first. The message must name the mod the player asked for, then
        // what else came along (the old message named Fabric API and Mod
        // Menu's version id).
        let (fabric_api, _) = planned_download(
            "P7dR8mSH",
            "fabric-api-version",
            "0.116.18+1.21.1",
            "fabric-api-0.116.18+1.21.1.jar",
            true,
        );
        let (mod_menu, mod_menu_artifact) = planned_download(
            "mOgUt4GM",
            "xhN1IvHi",
            "15.0.0",
            "modmenu-15.0.0.jar",
            false,
        );
        let (placeholder_api, _) = planned_download(
            "placeholder-project",
            "placeholder-version",
            "2.4.1",
            "placeholder-api-2.4.1.jar",
            true,
        );
        let plan = ResolvedInstallPlan {
            fingerprint: "test".into(),
            intent: todo_placeholder_intent(),
            operation: ResolvedOperation::Install {
                artifact: mod_menu_artifact,
            },
            dependencies: vec![],
            conflicts: vec![],
            files_to_add: vec![fabric_api, mod_menu, placeholder_api],
            files_to_remove: vec![],
            files_to_disable: vec![],
            files_to_promote: vec![],
            files_to_enable: vec![],
            snapshot: SnapshotPlan {
                label: "".into(),
                estimated_bytes: 0,
            },
            disk_estimate: DiskSpaceEstimate::zero(),
            warnings: vec![],
            blocking_errors: vec![],
            pending_choices: vec![],
            loader_change: None,
            created_at: "".into(),
            instance_state_hash: "".into(),
            registry_revision: "".into(),
        };

        let lines = installed_message_lines(&plan, "xhN1IvHi", "modmenu");
        assert_eq!(
            lines,
            vec![
                "Installed modmenu-15.0.0.jar (15.0.0)".to_string(),
                "Also installed 2 dependencies: fabric-api-0.116.18+1.21.1.jar, placeholder-api-2.4.1.jar"
                    .to_string(),
            ]
        );
    }
}
