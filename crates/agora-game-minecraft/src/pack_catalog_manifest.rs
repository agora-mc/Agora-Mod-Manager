//! Stage checked artifacts from a tier-1/2 file or the curated registry.

use super::*;
use crate::agora_pack_import::{verify_catalog_candidate, PackCandidate};
use crate::content_bridge::subdir_for_content_type;
use crate::curated_pack::CuratedPackService;
use crate::import::validate_pack_file;
use crate::override_sanitizer::{self, NamesPolicy, OverridePolicy};
use crate::pack_install::{self, OverrideSource, PackManifest};
use crate::pack_merge::{is_disabled, physical_path};
use agora_game_api::{HostDownload, Select};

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
        // An overrides archive is a release asset — the zip a pack author attached — not a
        // document. It goes through the same file path as a mod, so it gets a file's size cap and
        // a transfer's time budget instead of the 10 MiB a GitHub JSON reply is allowed.
        self.fetch_mod(url)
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
            candidate: raw_candidate(&entry.id, "mod", candidate),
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
    content_type: &str,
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
        content_type: content_type.into(),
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
        let content_type = candidate.content_type.as_str();
        if !matches!(content_type, "mod" | "resourcepack" | "shader" | "datapack") {
            return Err(error(format!(
                "The pack lists '{id}' with unsupported content type '{content_type}'."
            )));
        }
        let folder = subdir_for_content_type(content_type);
        let supplied_path = format!("{folder}/{}", candidate.filename);
        let logical = logical_path(&supplied_path);
        let filename = &logical[folder.len() + 1..];
        if !agora_game_api::path::is_safe_file_name(filename) {
            return Err(error(format!(
                "'{}' is not a usable pack filename.",
                candidate.filename
            )));
        }
        validate_pack_file(Path::new(&supplied_path))?;
        if content_type == "mod"
            && !Path::new(filename)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
        {
            return Err(error(format!("'{filename}' is not a mod JAR filename.")));
        }
        let path = physical_path(logical, !is_disabled(&supplied_path));
        if !paths.insert(fold_path_case(&path)) || !ids.insert(id.clone()) {
            return Err(error(format!(
                "The pack lists '{id}' or '{logical}' more than once."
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
    let inventory = if target.is_dir() {
        crate::pack_inventory::collect_pack_inventory(&target).map_err(error)?
    } else {
        Vec::new()
    };
    paths.clear();
    for file in &inventory {
        let logical = logical_path(&file.relative_path);
        if !paths.insert(fold_path_case(logical)) {
            return Err(error(format!(
                "The pack supplies '{logical}' more than once."
            )));
        }
    }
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
    let unpacked = root.join("overrides");
    let extracted = override_sanitizer::extract_selected(
        &root.join(archive),
        &unpacked,
        NamesPolicy::Refuse,
        &mut |name| {
            let path = override_destination(name);
            if let Err(error) = validate_pack_file(Path::new(path)) {
                return Select::Refuse(error.to_string());
            }
            if OverridePolicy::Standard.admits(path) {
                Select::Write
            } else {
                Select::LeaveOut("not a folder a pack's overrides may write".into())
            }
        },
    )?;
    let mut paths = BTreeSet::new();
    for name in extracted.extracted {
        let path = override_destination(&name);
        let path = if pack_planner::is_content_path(path) {
            physical_path(logical_path(path), !is_disabled(path))
        } else {
            path.to_owned()
        };
        if !paths.insert(fold_path_case(&path)) {
            return Err(error(format!(
                "The pack overrides supply '{path}' more than once."
            )));
        }
        let dest = safe_join(target, &path).map_err(error)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|err| error(err.to_string()))?;
        }
        fs::rename(unpacked.join(name), dest).map_err(|err| error(err.to_string()))?;
    }
    warnings.extend(
        extracted
            .left_out
            .into_iter()
            .map(|entry| format!("{} left out: {}", entry.path, entry.reason)),
    );
    Ok(())
}

fn override_destination(name: &str) -> &str {
    name.strip_prefix("overrides/").unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An overrides archive is the same kind of thing as a mod file: a release asset, not a
    /// document. The two routes refuse a bad URL in different places, so the error says which one
    /// ran — the asset route refuses the URL before any policy (`ERR_UNTRUSTED_SOURCE`), the
    /// document route refuses it inside the URL policy (`ERR_INVALID_URL`). No network is touched
    /// either way, and a pack whose overrides archive is over 10 MiB is what this decides.
    #[test]
    fn the_overrides_archive_is_fetched_like_a_mod_file() {
        let root = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_testing(root.path().to_owned());
        let sources = LiveSources(&ctx);
        let bad = "not a url";
        assert_eq!(
            sources.fetch_overrides(bad).unwrap_err().code(),
            "ERR_UNTRUSTED_SOURCE"
        );
        assert_eq!(
            sources.fetch_mod(bad).unwrap_err().code(),
            "ERR_UNTRUSTED_SOURCE"
        );
    }
}
