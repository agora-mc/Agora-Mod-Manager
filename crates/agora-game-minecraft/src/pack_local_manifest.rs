//! Stage the exact files referenced by a local Agora pack manifest.

use super::*;
use crate::agora_pack_import::{
    declared_pack_name, normalize_pin, parse_reviewed_agora_pack, verify_merge_candidate,
    AgoraPackEntry, AgoraPackInstance, CoreBackend, PackEntryParse,
};

pub(super) fn stage(
    (ctx, dir): (&Ctx, &Path),
    archive: &Path,
    target: &Path,
    hash: &str,
    prior: Option<&PackMember>,
) -> LauncherResult<(PackMember, Vec<InstalledMod>, Vec<String>)> {
    let archive = archive
        .to_str()
        .ok_or_else(|| error("The pack path is not valid Unicode."))?;
    let bytes = crate::pack_file_import::read_agora_pack_bytes(archive)?;
    let pack = parse_reviewed_agora_pack(&bytes, Some(hash))?;
    let mut member = local_member(prior);
    if prior.is_none() {
        member.source.provider = "local_file".into();
    }
    let name = declared_pack_name(&pack.instance);
    if !name.is_empty() {
        member.source.display_name = name.into();
    }
    member.revision.archive_sha256 = Some(hash.into());
    member.pins = PackPins {
        minecraft: Some(pack.instance.minecraft_version.clone()),
        loader: Some(pack.instance.loader.clone()),
        loader_version: Some(pack.instance.loader_version.clone()),
    };
    member.baseline.clear();
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut paths = BTreeSet::new();
    for parsed in pack.mods {
        let entry = match parsed {
            PackEntryParse::Entry(entry) => entry,
            PackEntryParse::Invalid { name, reason } => {
                return Err(error(format!("{name}: {reason}")))
            }
        };
        let pin = normalize_pin(&entry).map_err(error)?;
        let (path, bytes, installed) =
            if let Some(bytes) = local_bytes(dir, &entry, pin.as_deref())? {
                let path = mod_path(&entry.filename, entry.arrives_enabled())?;
                let mut installed = pack_planner::entry_for_artifact(&path, &sha2_256_hex(&bytes));
                installed.registry_id = entry.registry_id;
                installed.modrinth_id = entry.modrinth_id;
                installed.version = entry.version;
                (path, bytes, installed)
            } else {
                mismatch::resolve(fetch_entry(ctx, &pack.instance, &entry, pin, &mut warnings))?
            };
        if !paths.insert(fold_path_case(&path)) {
            return Err(error(format!("The pack lists '{path}' more than once.")));
        }
        write_staged(target, &path, &bytes).map_err(error)?;
        let project = installed
            .modrinth_id
            .as_ref()
            .map(|id| ("modrinth", id))
            .or_else(|| installed.registry_id.as_ref().map(|id| ("agora", id)));
        member.baseline.push(pack_state::BaselineFile {
            path,
            sha256: installed.sha256.clone(),
            size: bytes.len() as u64,
            project: project.map(|(_, id)| id.clone()),
            provider: project.map(|(provider, _)| provider.into()),
            version_id: None,
        });
        entries.push(installed);
    }
    member
        .baseline
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok((member, entries, warnings))
}

fn mod_path(filename: &str, enabled: bool) -> LauncherResult<String> {
    if !agora_game_api::path::is_safe_file_name(filename) {
        return Err(error(format!("'{filename}' is not a safe mod filename.")));
    }
    Ok(crate::pack_merge::physical_path(
        &format!("mods/{filename}"),
        enabled,
    ))
}

fn local_bytes(
    dir: &Path,
    entry: &AgoraPackEntry,
    pin: Option<&str>,
) -> LauncherResult<Option<Vec<u8>>> {
    let Some(pin) = pin.filter(|_| !entry.filename.is_empty()) else {
        return Ok(None);
    };
    for enabled in [entry.arrives_enabled(), !entry.arrives_enabled()] {
        let path = mod_path(&entry.filename, enabled)?;
        if file_hash(dir, &path)?.as_deref() == Some(pin) {
            let bytes = fs::read(dir.join(path)).map_err(|err| error(err.to_string()))?;
            if sha2_256_hex(&bytes) != pin {
                return Err(stale_review());
            }
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

async fn fetch_entry(
    ctx: &Ctx,
    runtime: &AgoraPackInstance,
    entry: &AgoraPackEntry,
    pin: Option<String>,
    warnings: &mut Vec<String>,
) -> LauncherResult<(String, Vec<u8>, InstalledMod)> {
    let candidate = CoreBackend::new(ctx.clone())
        .candidate_for_pack_merge(runtime, entry)
        .await?;
    if candidate.content_type != "mod" {
        return Err(error(format!(
            "'{}' is not a mod, but the pack lists it as one.",
            candidate.filename
        )));
    }
    let path = mod_path(&candidate.filename, entry.arrives_enabled())?;
    let bytes = ctx
        .http()
        .download(agora_game_api::HostDownload::Mod(&candidate.download_url))
        .await?;
    let verified = verify_merge_candidate(&candidate, pin.clone(), &bytes)?;
    if !verified && pin.is_none() && candidate.curator_pin.is_none() {
        warnings.push(format!("{} has no published hash.", candidate.filename));
    }
    let mut installed = pack_planner::entry_for_artifact(&path, &sha2_256_hex(&bytes));
    installed.registry_id = candidate.registry_id;
    installed.modrinth_id = candidate.modrinth_id;
    installed.version = Some(candidate.version);
    installed.source_url = Some(candidate.download_url);
    installed.source = candidate.source;
    installed.hash_verified = verified;
    Ok((path, bytes, installed))
}
