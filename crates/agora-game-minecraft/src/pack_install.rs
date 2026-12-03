use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackManifest {
    pub name: String,
    pub minecraft_version: String,
    pub loader: String,
    pub loader_version: String,
    pub mods: Vec<PackModEntry>,
    pub override_source: Option<OverrideSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackModEntry {
    pub id: String,
    pub source: String,
    pub version: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverrideSource {
    #[serde(rename = "type")]
    pub source_type: String,
    pub identifier: String,
    pub release_tag: String,
    pub asset_name: String,
    pub sha256: Option<String>,
}

fn is_valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn validate_override_source(source: &OverrideSource) -> Result<&str, String> {
    if source.source_type != "github_release" {
        return Err(format!(
            "Unsupported override source type: {}",
            source.source_type
        ));
    }

    let mut identifier_parts = source.identifier.split('/');
    let owner = identifier_parts.next().unwrap_or_default();
    let repository = identifier_parts.next().unwrap_or_default();
    if owner.is_empty()
        || repository.is_empty()
        || identifier_parts.next().is_some()
        || !owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        || !repository
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(
            "Override source identifier must be a GitHub owner/repository pair.".to_string(),
        );
    }

    if source.release_tag.trim().is_empty() || source.asset_name.trim().is_empty() {
        return Err("Override source must include a release tag and asset name.".to_string());
    }

    let sha256 = source
        .sha256
        .as_deref()
        .filter(|value| is_valid_sha256(value))
        .ok_or_else(|| {
            "Override bundles require a pinned 64-character SHA-256 hash before installation."
                .to_string()
        })?;

    Ok(sha256)
}

/// Parse a pack manifest from JSON string.
pub fn parse_pack_manifest(json: &str) -> Result<PackManifest, String> {
    let manifest: PackManifest =
        serde_json::from_str(json).map_err(|e| format!("Failed to parse pack manifest: {}", e))?;
    if manifest.name.trim().is_empty() {
        return Err("Pack manifest must have a non-empty 'name'".to_string());
    }
    if manifest.mods.is_empty() {
        return Err("Pack manifest must have at least one mod".to_string());
    }
    for (i, m) in manifest.mods.iter().enumerate() {
        if m.id.trim().is_empty() {
            return Err(format!("Pack manifest mod entry {} has an empty 'id'", i));
        }
        if m.source != "modrinth" && m.source != "agora" {
            return Err(format!(
                "Pack manifest mod entry {} has unsupported source '{}'",
                i, m.source
            ));
        }
        if m.status != "required" && m.status != "optional" {
            return Err(format!(
                "Pack manifest mod entry {} has unsupported status '{}'",
                i, m.status
            ));
        }
    }
    if let Some(overrides) = &manifest.override_source {
        validate_override_source(overrides)?;
    }
    Ok(manifest)
}

pub(crate) fn override_url(source: &OverrideSource) -> String {
    format!(
        "https://github.com/{}/releases/download/{}/{}",
        source.identifier,
        urlencoding::encode(&source.release_tag),
        urlencoding::encode(&source.asset_name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_pack_manifest_valid() {
        let json = r#"{
            "name": "Optimized Vanilla",
            "minecraft_version": "1.21",
            "loader": "fabric",
            "loader_version": "0.15.11",
            "mods": [
                { "id": "AANobbMI", "source": "modrinth", "version": "0.6.0", "status": "required" },
                { "id": "P7dR8mSH", "source": "modrinth", "version": "0.100.4", "status": "required" }
            ]
        }"#;
        let manifest = parse_pack_manifest(json).unwrap();
        assert_eq!(manifest.name, "Optimized Vanilla");
        assert_eq!(manifest.minecraft_version, "1.21");
        assert_eq!(manifest.loader, "fabric");
        assert_eq!(manifest.mods.len(), 2);
        assert!(manifest.override_source.is_none());
    }

    #[test]
    fn test_parse_pack_manifest_with_overrides() {
        let json = r#"{
            "name": "My Modpack",
            "minecraft_version": "1.21",
            "loader": "fabric",
            "loader_version": "0.15.11",
            "mods": [
                { "id": "AANobbMI", "source": "modrinth", "version": "0.6.0", "status": "required" }
            ],
            "override_source": {
                "type": "github_release",
                "identifier": "owner/repo",
                "release_tag": "v1.0.0",
                "asset_name": "overrides.zip",
                "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }
        }"#;
        let manifest = parse_pack_manifest(json).unwrap();
        let overrides = manifest.override_source.unwrap();
        assert_eq!(overrides.source_type, "github_release");
        assert_eq!(overrides.identifier, "owner/repo");
        assert_eq!(
            overrides.sha256,
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string())
        );
    }

    #[test]
    fn test_parse_pack_manifest_empty_name() {
        let json = r#"{
            "name": "",
            "minecraft_version": "1.21",
            "loader": "fabric",
            "loader_version": "0.15.11",
            "mods": [
                { "id": "AANobbMI", "source": "modrinth", "version": "0.6.0", "status": "required" }
            ]
        }"#;
        let err = parse_pack_manifest(json).unwrap_err();
        assert!(err.contains("name"));
    }

    #[test]
    fn test_parse_pack_manifest_empty_mods() {
        let json = r#"{
            "name": "Empty Pack",
            "minecraft_version": "1.21",
            "loader": "fabric",
            "loader_version": "0.15.11",
            "mods": []
        }"#;
        let err = parse_pack_manifest(json).unwrap_err();
        assert!(err.contains("at least one mod"));
    }

    #[test]
    fn test_parse_pack_manifest_missing_field() {
        let json = r#"{
            "name": "Broken Pack",
            "mods": []
        }"#;
        let err = parse_pack_manifest(json).unwrap_err();
        assert!(err.contains("Failed to parse"));
    }

    #[test]
    fn test_parse_pack_manifest_bad_source() {
        let json = r#"{
            "name": "Bad Source Pack",
            "minecraft_version": "1.21",
            "loader": "fabric",
            "loader_version": "0.15.11",
            "mods": [
                { "id": "test", "source": "curseforge", "version": "1.0", "status": "required" }
            ]
        }"#;
        let err = parse_pack_manifest(json).unwrap_err();
        assert!(err.contains("unsupported source"));
    }

    #[test]
    fn test_parse_pack_manifest_bad_status() {
        let json = r#"{
            "name": "Bad Status Pack",
            "minecraft_version": "1.21",
            "loader": "fabric",
            "loader_version": "0.15.11",
            "mods": [
                { "id": "test", "source": "modrinth", "version": "1.0", "status": "invalid" }
            ]
        }"#;
        let err = parse_pack_manifest(json).unwrap_err();
        assert!(err.contains("unsupported status"));
    }

    #[test]
    fn test_parse_pack_manifest_rejects_override_without_pinned_hash() {
        let json = r#"{
            "name": "Unsafe Override Pack",
            "minecraft_version": "1.21",
            "loader": "fabric",
            "loader_version": "0.15.11",
            "mods": [
                { "id": "AANobbMI", "source": "modrinth", "version": "0.6.0", "status": "required" }
            ],
            "override_source": {
                "type": "github_release",
                "identifier": "owner/repo",
                "release_tag": "v1.0.0",
                "asset_name": "overrides.zip"
            }
        }"#;
        let err = parse_pack_manifest(json).unwrap_err();
        assert!(err.contains("SHA-256"));
    }
}
