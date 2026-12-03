//! Stage checked artifacts from a tier-1/2 file or the curated registry.

use super::*;
use crate::agora_pack_import::{verify_catalog_candidate, PackCandidate};
use crate::curated_pack::CuratedPackService;
use crate::pack_install::{self, OverrideSource, PackManifest};
use agora_game_api::HostDownload;

pub(crate) struct ResolvedPack {
    pub name: String,
    pub pins: PackPins,
    pub release: Option<String>,
    pub kit: bool,
    pub mods: Vec<ResolvedMod>,
    pub overrides: Option<OverrideSource>,
    pub warnings: Vec<String>,
}

pub(crate) struct ResolvedMod {
    pub id: String,
    pub status: String,
    pub candidate: PackCandidate,
}

pub(crate) trait Sources {
    fn catalog(
        &self,
        id: &str,
        selection: &CatalogSelection,
        instance: &PackPins,
    ) -> LauncherResult<ResolvedPack>;
    fn manifest(&self, manifest: PackManifest) -> LauncherResult<ResolvedPack>;
    fn fetch_mod(&self, url: &str) -> LauncherResult<Vec<u8>>;
    fn fetch_overrides(&self, url: &str) -> LauncherResult<Vec<u8>>;
}

pub(super) struct LiveSources<'a>(pub &'a Ctx);

impl Sources for LiveSources<'_> {
    fn catalog(
        &self,
        id: &str,
        selection: &CatalogSelection,
        instance: &PackPins,
    ) -> LauncherResult<ResolvedPack> {
        let service = CuratedPackService::new(self.0.clone());
        mismatch::resolve(service.resolve_for_merge(id, selection, instance))
    }

    fn manifest(&self, manifest: PackManifest) -> LauncherResult<ResolvedPack> {
        mismatch::resolve(resolve_manifest(self.0, manifest))
    }

    fn fetch_mod(&self, url: &str) -> LauncherResult<Vec<u8>> {
        mismatch::resolve(async { Ok(self.0.http().download(HostDownload::Mod(url)).await?) })
    }

    fn fetch_overrides(&self, url: &str) -> LauncherResult<Vec<u8>> {
        crate::host_http::blocking_checked_get_bytes(
            self.0.http(),
            crate::host_http::ClientCategory::GitHub,
            url,
        )
    }
}

async fn resolve_manifest(ctx: &Ctx, manifest: PackManifest) -> LauncherResult<ResolvedPack> {
    let resolver = crate::resolver::Resolver::new(ctx.clone());
    let mut mods = Vec::new();
    let mut warnings = Vec::new();
    for entry in manifest.mods {
        let versions = match resolver
            .list_raw_modrinth_versions_for(
                &entry.id,
                &manifest.minecraft_version,
                &manifest.loader,
                "mod",
            )
            .await
        {
            Ok(versions) => versions,
            Err(error) if entry.status == "optional" => {
                warnings.push(format!("Left out {} (optional): {error}", entry.id));
                continue;
            }
            Err(error) => return Err(error),
        };
        let candidate = versions.into_iter().find(|candidate| {
            entry.version.as_ref().is_none_or(|version| {
                version == &candidate.version || version == &candidate.version_id
            })
        });
        let Some(candidate) = candidate else {
            let reason = format!(
                "No build of '{}' matches its version and the pack's runtime pins.",
                entry.id
            );
            if entry.status == "optional" {
                warnings.push(format!("Left out {} (optional): {reason}", entry.id));
                continue;
            }
            return Err(error(reason));
        };
        mods.push(ResolvedMod {
            candidate: raw_candidate(&entry.id, candidate),
            id: entry.id,
            status: entry.status,
        });
    }
    Ok(ResolvedPack {
        name: manifest.name,
        pins: PackPins {
            minecraft: Some(manifest.minecraft_version),
            loader: Some(manifest.loader),
            loader_version: Some(manifest.loader_version),
        },
        release: None,
        kit: false,
        mods,
        overrides: manifest.override_source,
        warnings,
    })
}

pub(crate) fn raw_candidate(
    project: &str,
    build: crate::resolver::RawModrinthVersionCandidate,
) -> PackCandidate {
    PackCandidate {
        version: build.version,
        filename: build.filename,
        download_url: build.download_url,
        sha1: build.sha1,
        sha512: build.sha512,
        expected_sha256: None,
        curator_pin: None,
        content_type: "mod".into(),
        registry_id: None,
        modrinth_id: Some(project.into()),
        source: "modrinth_raw".into(),
    }
}

#[derive(Clone)]
pub(super) struct ModOption {
    pub key: String,
    pub mod_id: String,
    pub path: String,
    pub default: bool,
}

pub(super) fn stage(
    root: &Path,
    member: &mut PackMember,
    pack: ResolvedPack,
    sources: &impl Sources,
    warnings: &mut Vec<String>,
) -> LauncherResult<(PathBuf, Vec<InstalledMod>, Vec<ModOption>)> {
    let target = root.join("files");
    let mut downloads = BTreeMap::new();
    let mut paths = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut options = Vec::new();
    warnings.extend(pack.warnings);
    for ResolvedMod {
        id,
        status,
        candidate,
    } in pack.mods
    {
        if candidate.content_type != "mod"
            || !agora_game_api::path::is_safe_file_name(&candidate.filename)
        {
            return Err(error(format!(
                "'{}' is not a usable mod filename.",
                candidate.filename
            )));
        }
        let path = format!("mods/{}", candidate.filename);
        if !paths.insert(fold_path_case(&path)) || !ids.insert(id.clone()) {
            return Err(error(format!(
                "The pack lists '{id}' or '{path}' more than once."
            )));
        }
        let bytes = sources.fetch_mod(&candidate.download_url)?;
        verify_catalog_candidate(&candidate, &bytes)?;
        write_staged(&target, &path, &bytes).map_err(error)?;
        if status == "optional" || status == "recommended" {
            let key = match &member.source.project {
                Some(project) => format!("{project}:{id}"),
                None => id.clone(),
            };
            options.push(ModOption {
                key,
                mod_id: id,
                path: path.clone(),
                default: status == "recommended",
            });
        }
        downloads.insert(path, candidate);
    }
    if let Some(bundle) = pack.overrides {
        stage_overrides(root, &target, &bundle, sources, warnings)?;
    }
    if !target.is_dir() {
        return Err(no_installable_archive_files());
    }
    let inventory = crate::pack_inventory::collect_pack_inventory(&target).map_err(error)?;
    let mut entries = Vec::new();
    member.baseline.clear();
    for file in inventory {
        let mut file = pack_state::BaselineFile::from(file);
        let download = downloads.remove(&file.path);
        if crate::content_bridge::tracked_content_type(logical_path(&file.path)).is_some() {
            let mut entry = pack_planner::entry_for_artifact(&file.path, &file.sha256);
            if let Some(candidate) = download {
                file.project = candidate
                    .modrinth_id
                    .clone()
                    .or_else(|| candidate.registry_id.clone());
                file.provider = candidate
                    .modrinth_id
                    .as_ref()
                    .map(|_| "modrinth".into())
                    .or_else(|| candidate.registry_id.as_ref().map(|_| "agora".into()));
                entry.modrinth_id = candidate.modrinth_id;
                entry.registry_id = candidate.registry_id;
                entry.version = Some(candidate.version);
                entry.source_url = Some(crate::import_service::strip_url_query(
                    &candidate.download_url,
                ));
                entry.source = candidate.source;
            }
            entry.hash_verified = true;
            entries.push(entry);
        }
        member.baseline.push(file);
    }
    if !downloads.is_empty() {
        return Err(error("Some staged downloads could not be inventoried."));
    }
    member.source.display_name = pack.name;
    member.pins = pack.pins;
    Ok((target, entries, options))
}

fn stage_overrides(
    root: &Path,
    target: &Path,
    bundle: &OverrideSource,
    sources: &impl Sources,
    warnings: &mut Vec<String>,
) -> LauncherResult<()> {
    let expected = pack_install::validate_override_source(bundle).map_err(error)?;
    let data = sources.fetch_overrides(&pack_install::override_url(bundle))?;
    if data.len() as u64 > crate::override_sanitizer::MAX_ZIP_SIZE {
        return Err(error("Override bundle exceeds the compressed size limit."));
    }
    let actual = sha2_256_hex(&data);
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(error(format!(
            "SHA-256 mismatch for override bundle: expected {expected}, got {actual}"
        )));
    }
    let archive = "overrides.zip";
    write_staged(root, archive, &data).map_err(error)?;
    let extracted = crate::override_sanitizer::extract_overrides(&root.join(archive), target)?;
    warnings.extend(
        extracted
            .left_out
            .into_iter()
            .map(|entry| format!("{} left out: {}", entry.path, entry.reason)),
    );
    Ok(())
}
