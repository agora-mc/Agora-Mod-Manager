//! Adapt a pack's entries to an existing instance's version and loader
//! (MASTER_SPEC §34.6 (b)).
//!
//! Pure resolution step with no instance writes: given the pack's
//! [`InstalledMod`] list, the pack's [`PackPins`], the instance's [`PackPins`],
//! and a [`ModrinthChecker`], resolves each mod (`content_type == "mod"`) by
//! project id for the instance's Minecraft version and loader, leaving non-mod
//! content untouched as [`AdaptOutcome::Unknown`] ("can't be checked").

use crate::migration_report::{
    generate_migration_report, InstalledMod, MigrationStatus, ModrinthChecker, NoopSuccessorLookup,
    TargetBuildInfo,
};
use crate::pack_inventory::pack_state::PackPins;
use crate::version_migration::{has_verifiable_hash, loaders_match, validate_filename};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Outcome of adapting a single pack entry to the instance's target pins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdaptOutcome {
    /// Resolved to a compatible target build for the instance's version/loader.
    Adapted,
    /// Already compatible with the instance's version/loader; no swap needed.
    Unchanged,
    /// No compatible build exists for the target version/loader.
    Unavailable,
    /// Cannot be resolved or checked (no project id, resolver error, or non-mod content).
    Unknown,
}

/// One pack entry after adaptation resolution, carrying the original entry and
/// any resolved [`TargetBuildInfo`] (with its published `sha512`/`sha1`/URL).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptedEntry {
    /// The entry as shipped by the pack.
    pub original: InstalledMod,
    /// Modrinth project id used for resolution, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Adaptation outcome for this entry.
    pub outcome: AdaptOutcome,
    /// Resolved target build when `outcome == AdaptOutcome::Adapted`.
    /// `sha256` is intentionally not populated here; the apply layer verifies
    /// against `target`'s published `sha512`/`sha1` and hashes the downloaded bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TargetBuildInfo>,
    /// For `Adapted` entries, whether `target` carries a verifiable published hash
    /// (`sha512` or `sha1`). `None` when no target build is attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_verifiable_hash: Option<bool>,
    /// Human-readable explanation for `Unavailable`, `Unknown`, or missing hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Error code from the resolver when a lookup failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// Summary counts over [`AdaptReport::entries`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AdaptSummary {
    pub total: usize,
    pub adapted: usize,
    pub unchanged: usize,
    pub unavailable: usize,
    pub unknown: usize,
}

/// Result of adapting a pack's entries to an instance's [`PackPins`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptReport {
    pub pack_pins: PackPins,
    pub adapted_to: PackPins,
    pub summary: AdaptSummary,
    pub entries: Vec<AdaptedEntry>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn is_mod_content(entry: &InstalledMod) -> bool {
    entry.content_type.trim().eq_ignore_ascii_case("mod")
}

fn modrinth_project_id(entry: &InstalledMod) -> Option<String> {
    if let Some(id) = non_empty_trimmed(entry.modrinth_id.as_deref()) {
        return Some(id.to_string());
    }
    entry
        .provider
        .as_ref()
        .filter(|origin| origin.provider_id.eq_ignore_ascii_case("modrinth"))
        .and_then(|origin| non_empty_trimmed(Some(&origin.project_id)))
        .map(str::to_string)
}

fn normalize_pins(pins: &PackPins) -> PackPins {
    let minecraft = non_empty_trimmed(pins.minecraft.as_deref()).map(str::to_string);
    let loader = non_empty_trimmed(pins.loader.as_deref()).map(|s| s.to_ascii_lowercase());
    let loader_version = if loader.as_deref() == Some("vanilla") {
        None
    } else {
        non_empty_trimmed(pins.loader_version.as_deref()).map(str::to_string)
    };
    PackPins {
        minecraft,
        loader,
        loader_version,
    }
}

fn same_mc_and_loader(pack_pins: &PackPins, instance_pins: &PackPins) -> bool {
    let Some(pack_mc) = non_empty_trimmed(pack_pins.minecraft.as_deref()) else {
        return false;
    };
    let Some(inst_mc) = non_empty_trimmed(instance_pins.minecraft.as_deref()) else {
        return false;
    };
    let Some(pack_loader) = non_empty_trimmed(pack_pins.loader.as_deref()) else {
        return false;
    };
    let Some(inst_loader) = non_empty_trimmed(instance_pins.loader.as_deref()) else {
        return false;
    };
    pack_mc == inst_mc && loaders_match(pack_loader, inst_loader)
}

fn loader_build_differs_note(pack_pins: &PackPins, instance_pins: &PackPins) -> Option<String> {
    let pack_norm = normalize_pins(pack_pins);
    let inst_norm = normalize_pins(instance_pins);
    let pack_lv = pack_norm.loader_version.as_deref();
    let inst_lv = inst_norm.loader_version.as_deref();
    if pack_lv == inst_lv {
        return None;
    }
    let loader = inst_norm.loader.as_deref().unwrap_or("loader");
    let pack_label = pack_lv.unwrap_or("unspecified");
    let inst_label = inst_lv.unwrap_or("unspecified");
    Some(format!(
        "Pack pins {loader} {pack_label} while instance uses {loader} {inst_label}; mods were kept unchanged and loader version ranges will be checked by the planner."
    ))
}

fn summarize(entries: &[AdaptedEntry]) -> AdaptSummary {
    let mut summary = AdaptSummary {
        total: entries.len(),
        ..Default::default()
    };
    for entry in entries {
        match entry.outcome {
            AdaptOutcome::Adapted => summary.adapted += 1,
            AdaptOutcome::Unchanged => summary.unchanged += 1,
            AdaptOutcome::Unavailable => summary.unavailable += 1,
            AdaptOutcome::Unknown => summary.unknown += 1,
        }
    }
    summary
}

fn unchanged_entry(original: InstalledMod, project_id: Option<String>) -> AdaptedEntry {
    AdaptedEntry {
        original,
        project_id,
        outcome: AdaptOutcome::Unchanged,
        target: None,
        has_verifiable_hash: None,
        reason: None,
        error_code: None,
    }
}

fn unknown_for_missing_pin(
    entries: &[InstalledMod],
    pack_pins: &PackPins,
    adapted_to: PackPins,
    mod_reason: &str,
    mut warnings: Vec<String>,
    warning: String,
) -> AdaptReport {
    warnings.push(warning);
    let adapted_entries: Vec<AdaptedEntry> = entries
        .iter()
        .cloned()
        .map(|entry| {
            let is_mod = is_mod_content(&entry);
            let project_id = is_mod.then(|| modrinth_project_id(&entry)).flatten();
            let reason = if is_mod {
                mod_reason
            } else {
                "Non-mod content can't be checked; passed through unchanged."
            };
            AdaptedEntry {
                original: entry,
                project_id,
                outcome: AdaptOutcome::Unknown,
                target: None,
                has_verifiable_hash: None,
                reason: Some(reason.into()),
                error_code: None,
            }
        })
        .collect();
    let summary = summarize(&adapted_entries);
    AdaptReport {
        pack_pins: pack_pins.clone(),
        adapted_to,
        summary,
        entries: adapted_entries,
        warnings,
    }
}

/// Adapt `entries` (shipped at `pack_pins`) to `instance_pins` using `checker`.
///
/// Pure resolution step: writes nothing to disk and makes no `ModrinthChecker`
/// calls when `entries` is empty, when `pack_pins` and `instance_pins` match on
/// Minecraft version and loader, or for non-mod content (`content_type != "mod"`).
pub async fn adapt_pack(
    entries: &[InstalledMod],
    pack_pins: &PackPins,
    instance_pins: &PackPins,
    checker: &dyn ModrinthChecker,
) -> AdaptReport {
    let adapted_to = normalize_pins(instance_pins);
    let mut warnings = Vec::new();
    if entries.is_empty() {
        return AdaptReport {
            pack_pins: pack_pins.clone(),
            adapted_to,
            summary: AdaptSummary::default(),
            entries: Vec::new(),
            warnings,
        };
    }

    if same_mc_and_loader(pack_pins, instance_pins) {
        if let Some(note) = loader_build_differs_note(pack_pins, instance_pins) {
            warnings.push(note);
        }
        let adapted_entries: Vec<AdaptedEntry> = entries
            .iter()
            .cloned()
            .map(|entry| {
                let project_id = is_mod_content(&entry)
                    .then(|| modrinth_project_id(&entry))
                    .flatten();
                unchanged_entry(entry, project_id)
            })
            .collect();
        let summary = summarize(&adapted_entries);
        return AdaptReport {
            pack_pins: pack_pins.clone(),
            adapted_to,
            summary,
            entries: adapted_entries,
            warnings,
        };
    }

    let Some(target_mc) = adapted_to.minecraft.as_deref() else {
        return unknown_for_missing_pin(
            entries,
            pack_pins,
            adapted_to,
            "Instance has no target Minecraft version pin.",
            warnings,
            "Instance has no target Minecraft version pin; mods cannot be resolved.".into(),
        );
    };

    let Some(target_loader) = adapted_to.loader.as_deref() else {
        return unknown_for_missing_pin(
            entries,
            pack_pins,
            adapted_to,
            "Instance has no target loader pin.",
            warnings,
            "Instance has no target loader pin; mods cannot be resolved.".into(),
        );
    };
    let source_mc = non_empty_trimmed(pack_pins.minecraft.as_deref()).unwrap_or("");

    // Only `content_type == "mod"` entries go through ModrinthChecker.
    // Populate `modrinth_id` from `provider` (if Modrinth) on the working copy
    // so `generate_migration_report` resolves it via the shared path.
    let mut mod_inputs: Vec<(usize, InstalledMod, Option<String>)> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        if !is_mod_content(entry) {
            continue;
        }
        let pid = modrinth_project_id(entry);
        let mut normalized = entry.clone();
        if non_empty_trimmed(normalized.modrinth_id.as_deref()).is_none() {
            normalized.modrinth_id = pid.clone();
        }
        mod_inputs.push((idx, normalized, pid));
    }

    let mod_slice: Vec<InstalledMod> = mod_inputs.iter().map(|(_, m, _)| m.clone()).collect();
    let migration = generate_migration_report(
        "",
        source_mc,
        target_mc,
        target_loader,
        &mod_slice,
        checker,
        &NoopSuccessorLookup,
    )
    .await;

    // `generate_migration_report` sorts `migration.mods` by `filename`; index
    // them in queues by filename so duplicate filenames still pair 1:1.
    let mut by_filename: std::collections::HashMap<String, VecDeque<_>> =
        std::collections::HashMap::new();
    for item in migration.mods {
        by_filename
            .entry(item.filename.clone())
            .or_default()
            .push_back(item);
    }

    let mut resolved_mods: Vec<Option<AdaptedEntry>> = vec![None; entries.len()];
    for (idx, original, pid) in mod_inputs {
        let Some(report_entry) = by_filename
            .get_mut(&original.filename)
            .and_then(VecDeque::pop_front)
        else {
            resolved_mods[idx] = Some(AdaptedEntry {
                original: entries[idx].clone(),
                project_id: pid,
                outcome: AdaptOutcome::Unknown,
                target: None,
                has_verifiable_hash: None,
                reason: Some("Resolver omitted entry from migration report.".into()),
                error_code: None,
            });
            continue;
        };

        let raw_original = entries[idx].clone();
        let adapted = match report_entry.status {
            MigrationStatus::Unclassifiable => AdaptedEntry {
                original: raw_original,
                project_id: pid,
                outcome: AdaptOutcome::Unknown,
                target: None,
                has_verifiable_hash: None,
                reason: Some("No Modrinth project id; cannot re-resolve.".into()),
                error_code: None,
            },
            MigrationStatus::Unknown => AdaptedEntry {
                original: raw_original,
                project_id: pid,
                outcome: AdaptOutcome::Unknown,
                target: None,
                has_verifiable_hash: None,
                reason: report_entry
                    .error_message
                    .or_else(|| Some("Resolver failed to check target compatibility.".into())),
                error_code: report_entry.error_code,
            },
            MigrationStatus::NotYet | MigrationStatus::Abandoned | MigrationStatus::Superseded => {
                AdaptedEntry {
                    original: raw_original,
                    project_id: pid,
                    outcome: AdaptOutcome::Unavailable,
                    target: None,
                    has_verifiable_hash: None,
                    reason: Some(format!(
                        "No compatible build for Minecraft {target_mc} ({target_loader})."
                    )),
                    error_code: None,
                }
            }
            MigrationStatus::Ready => match report_entry.target_build {
                None => AdaptedEntry {
                    original: raw_original,
                    project_id: pid,
                    outcome: AdaptOutcome::Unknown,
                    target: None,
                    has_verifiable_hash: None,
                    reason: Some(
                        "Resolver reported a compatible build without build metadata.".into(),
                    ),
                    error_code: None,
                },
                Some(target) => {
                    if let Err(err) = validate_filename(&target.filename) {
                        AdaptedEntry {
                            original: raw_original,
                            project_id: pid,
                            outcome: AdaptOutcome::Unknown,
                            target: None,
                            has_verifiable_hash: None,
                            reason: Some(format!("Target build rejected: {err}")),
                            error_code: None,
                        }
                    } else if target.download_url.trim().is_empty() {
                        AdaptedEntry {
                            original: raw_original,
                            project_id: pid,
                            outcome: AdaptOutcome::Unknown,
                            target: None,
                            has_verifiable_hash: None,
                            reason: Some("Target build has no download URL.".into()),
                            error_code: None,
                        }
                    } else {
                        let verifiable = has_verifiable_hash(&target);
                        let reason = if !verifiable {
                            warnings.push(format!(
                                "{}: target build {} ({}) has no verifiable hash.",
                                raw_original.filename, target.version_number, target.filename
                            ));
                            Some("Target build has no verifiable hash.".into())
                        } else {
                            None
                        };
                        if target.is_prerelease {
                            warnings.push(format!(
                                "{} will adapt to prerelease build {} ({}).",
                                raw_original.filename, target.version_number, target.filename
                            ));
                        }
                        AdaptedEntry {
                            original: raw_original,
                            project_id: pid,
                            outcome: AdaptOutcome::Adapted,
                            target: Some(target),
                            has_verifiable_hash: Some(verifiable),
                            reason,
                            error_code: None,
                        }
                    }
                }
            },
        };
        resolved_mods[idx] = Some(adapted);
    }

    let adapted_entries: Vec<AdaptedEntry> = entries
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            if let Some(resolved) = resolved_mods[idx].take() {
                resolved
            } else {
                // Non-mod content (configs, scripts, datapacks, resource packs, shaders):
                // counted as unknown ("can't be checked") and passed through unchanged.
                AdaptedEntry {
                    original: entry.clone(),
                    project_id: None,
                    outcome: AdaptOutcome::Unknown,
                    target: None,
                    has_verifiable_hash: None,
                    reason: Some(format!(
                        "Non-mod content ({}) can't be checked; passed through unchanged.",
                        entry.content_type
                    )),
                    error_code: None,
                }
            }
        })
        .collect();

    let summary = summarize(&adapted_entries);
    AdaptReport {
        pack_pins: pack_pins.clone(),
        adapted_to,
        summary,
        entries: adapted_entries,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration_report::{test_mod, LauncherError, SupportInfo};
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct FakeChecker {
        answers: HashMap<String, Result<SupportInfo, LauncherError>>,
        calls: Mutex<Vec<(String, String, String, String)>>,
    }

    impl FakeChecker {
        fn new() -> Self {
            Self {
                answers: HashMap::new(),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn with_build(mut self, project_id: &str, build: TargetBuildInfo) -> Self {
            self.answers.insert(
                project_id.to_ascii_lowercase(),
                Ok(SupportInfo {
                    has_target_build: true,
                    last_updated: None,
                    target_build: Some(build),
                }),
            );
            self
        }

        fn with_unavailable(mut self, project_id: &str) -> Self {
            self.answers.insert(
                project_id.to_ascii_lowercase(),
                Ok(SupportInfo {
                    has_target_build: false,
                    last_updated: None,
                    target_build: None,
                }),
            );
            self
        }

        fn with_error(mut self, project_id: &str, code: &str, message: &str) -> Self {
            self.answers.insert(
                project_id.to_ascii_lowercase(),
                Err(LauncherError::Generic {
                    code: code.to_string(),
                    message: message.to_string(),
                }),
            );
            self
        }

        fn recorded_calls(&self) -> Vec<(String, String, String, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ModrinthChecker for FakeChecker {
        async fn check_target_support(
            &self,
            project_id: &str,
            target_version: &str,
            loader: &str,
            content_type: &str,
        ) -> Result<SupportInfo, LauncherError> {
            self.calls.lock().unwrap().push((
                project_id.to_string(),
                target_version.to_string(),
                loader.to_string(),
                content_type.to_string(),
            ));
            match self.answers.get(&project_id.to_ascii_lowercase()) {
                Some(Ok(info)) => Ok(info.clone()),
                Some(Err(LauncherError::Generic { code, message })) => {
                    Err(LauncherError::Generic {
                        code: code.clone(),
                        message: message.clone(),
                    })
                }
                Some(Err(other)) => Err(LauncherError::Generic {
                    code: other.code(),
                    message: other.to_string(),
                }),
                None => Err(LauncherError::Generic {
                    code: "ERR_NOT_MOCKED".into(),
                    message: format!("no mock for {project_id}"),
                }),
            }
        }
    }

    fn pins(mc: &str, loader: &str, loader_version: &str) -> PackPins {
        PackPins {
            minecraft: Some(mc.to_string()),
            loader: Some(loader.to_string()),
            loader_version: Some(loader_version.to_string()),
        }
    }

    fn target_build(filename: &str, version: &str) -> TargetBuildInfo {
        TargetBuildInfo {
            version_id: format!("ver-{version}"),
            version_number: version.to_string(),
            filename: filename.to_string(),
            download_url: format!("https://cdn.modrinth.com/data/proj/versions/{filename}"),
            sha1: None,
            sha512: Some("ab".repeat(64)),
            size: Some(4096),
            is_prerelease: false,
        }
    }

    #[tokio::test]
    async fn adapts_mod_to_newest_build_for_instance_version() {
        let entries = vec![test_mod(
            "sodium-0.5.8.jar",
            Some("AANobbMI"),
            None,
            "modrinth",
        )];
        let pack_pins = pins("1.20.1", "fabric", "0.15.11");
        let inst_pins = pins("1.21.4", "fabric", "0.16.10");
        let expected = target_build("sodium-fabric-0.6.5.jar", "0.6.5");
        let checker = FakeChecker::new().with_build("AANobbMI", expected.clone());

        let report = adapt_pack(&entries, &pack_pins, &inst_pins, &checker).await;

        assert_eq!(report.adapted_to, inst_pins);
        assert_eq!(report.summary.total, 1);
        assert_eq!(report.summary.adapted, 1);
        assert_eq!(report.entries[0].outcome, AdaptOutcome::Adapted);
        assert_eq!(report.entries[0].target.as_ref(), Some(&expected));
        assert_eq!(report.entries[0].has_verifiable_hash, Some(true));
        // sha256 on original is not invented/overwritten pre-download.
        assert_eq!(report.entries[0].original.sha256, "aa".repeat(32));
        assert_eq!(
            checker.recorded_calls(),
            vec![(
                "AANobbMI".into(),
                "1.21.4".into(),
                "fabric".into(),
                "mod".into()
            )]
        );
    }

    #[tokio::test]
    async fn unavailable_mod_is_still_listed_not_dropped() {
        let entries = vec![test_mod(
            "legacy-mod-1.0.jar",
            Some("legacy-id"),
            None,
            "modrinth",
        )];
        let checker = FakeChecker::new().with_unavailable("legacy-id");

        let report = adapt_pack(
            &entries,
            &pins("1.20.1", "fabric", "0.15.0"),
            &pins("1.21.4", "fabric", "0.16.0"),
            &checker,
        )
        .await;

        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.summary.unavailable, 1);
        assert_eq!(report.entries[0].outcome, AdaptOutcome::Unavailable);
        assert_eq!(report.entries[0].original.filename, "legacy-mod-1.0.jar");
        assert!(report.entries[0].target.is_none());
    }

    #[tokio::test]
    async fn mod_without_project_id_is_unknown() {
        let entries = vec![test_mod("manual.jar", None, None, "manual")];
        let checker = FakeChecker::new();

        let report = adapt_pack(
            &entries,
            &pins("1.20.1", "fabric", "0.15.0"),
            &pins("1.21.4", "fabric", "0.16.0"),
            &checker,
        )
        .await;

        assert_eq!(report.summary.unknown, 1);
        assert_eq!(report.entries[0].outcome, AdaptOutcome::Unknown);
        assert!(report.entries[0].target.is_none());
        assert!(checker.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn config_and_datapack_are_unknown_and_passed_through_unchanged() {
        let mut config = test_mod("config/sodium.json", None, None, "pack_override");
        config.content_type = "config".to_string();
        let mut datapack = test_mod("world-tweaks.zip", Some("dp-proj"), None, "modrinth");
        datapack.content_type = "datapack".to_string();

        let checker = FakeChecker::new().with_build("dp-proj", target_build("new-dp.zip", "2.0"));
        let report = adapt_pack(
            &[config, datapack],
            &pins("1.20.1", "fabric", "0.15.0"),
            &pins("1.21.4", "fabric", "0.16.0"),
            &checker,
        )
        .await;

        assert!(
            checker.recorded_calls().is_empty(),
            "non-mod content must never call ModrinthChecker"
        );
        assert_eq!(report.summary.total, 2);
        assert_eq!(report.summary.unknown, 2);
        for entry in &report.entries {
            assert_eq!(entry.outcome, AdaptOutcome::Unknown);
            assert!(entry.target.is_none());
        }
        assert_eq!(report.entries[0].original.filename, "config/sodium.json");
        assert_eq!(report.entries[1].original.filename, "world-tweaks.zip");
    }

    #[tokio::test]
    async fn equal_pins_leave_all_mods_unchanged_with_no_resolver_calls() {
        let entries = vec![
            test_mod("a.jar", Some("proj-a"), None, "modrinth"),
            test_mod("b.jar", Some("proj-b"), None, "modrinth"),
        ];
        let same = pins("1.21.4", "fabric", "0.16.10");
        let checker = FakeChecker::new();

        let report = adapt_pack(&entries, &same, &same, &checker).await;

        assert!(checker.recorded_calls().is_empty());
        assert_eq!(report.summary.unchanged, 2);
        assert_eq!(report.adapted_to, same);
        assert!(report.warnings.is_empty());
        for entry in &report.entries {
            assert_eq!(entry.outcome, AdaptOutcome::Unchanged);
            assert!(entry.target.is_none());
        }
    }

    #[tokio::test]
    async fn same_mc_and_loader_different_loader_build_skips_resolution_and_notes_difference() {
        let entries = vec![test_mod("a.jar", Some("proj-a"), None, "modrinth")];
        let pack_pins = pins("1.21.4", "fabric", "0.16.5");
        let inst_pins = pins("1.21.4", "fabric", "0.16.10");
        let checker = FakeChecker::new();

        let report = adapt_pack(&entries, &pack_pins, &inst_pins, &checker).await;

        assert!(checker.recorded_calls().is_empty());
        assert_eq!(report.summary.unchanged, 1);
        assert_eq!(report.entries[0].outcome, AdaptOutcome::Unchanged);
        assert_eq!(report.adapted_to, inst_pins);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("0.16.5") && w.contains("0.16.10")),
            "expected loader build difference note, got {:?}",
            report.warnings
        );
    }

    #[tokio::test]
    async fn empty_pack_returns_empty_report() {
        let checker = FakeChecker::new();
        let inst_pins = pins("1.21.4", "fabric", "0.16.10");

        let report = adapt_pack(
            &[],
            &pins("1.20.1", "fabric", "0.15.0"),
            &inst_pins,
            &checker,
        )
        .await;

        assert!(report.entries.is_empty());
        assert_eq!(report.summary, AdaptSummary::default());
        assert_eq!(report.adapted_to, inst_pins);
        assert!(checker.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn resolver_error_is_reported_per_mod_without_aborting_others() {
        let entries = vec![
            test_mod("broken.jar", Some("proj-err"), None, "modrinth"),
            test_mod("ok.jar", Some("proj-ok"), None, "modrinth"),
        ];
        let ok_build = target_build("ok-2.0.jar", "2.0");
        let checker = FakeChecker::new()
            .with_error("proj-err", "ERR_NETWORK", "modrinth timed out")
            .with_build("proj-ok", ok_build.clone());

        let report = adapt_pack(
            &entries,
            &pins("1.20.1", "fabric", "0.15.0"),
            &pins("1.21.4", "fabric", "0.16.0"),
            &checker,
        )
        .await;

        assert_eq!(report.summary.total, 2);
        assert_eq!(report.summary.unknown, 1);
        assert_eq!(report.summary.adapted, 1);

        assert_eq!(report.entries[0].outcome, AdaptOutcome::Unknown);
        assert_eq!(report.entries[0].error_code.as_deref(), Some("ERR_NETWORK"));
        assert!(report.entries[0]
            .reason
            .as_deref()
            .is_some_and(|msg| msg.contains("modrinth timed out")));

        assert_eq!(report.entries[1].outcome, AdaptOutcome::Adapted);
        assert_eq!(report.entries[1].target.as_ref(), Some(&ok_build));
    }

    #[tokio::test]
    async fn build_without_verifiable_hash_is_reported_without_inventing_hash() {
        let entries = vec![test_mod("unhashed.jar", Some("proj-u"), None, "modrinth")];
        let mut build = target_build("unhashed-2.0.jar", "2.0");
        build.sha512 = None;
        build.sha1 = None;
        let checker = FakeChecker::new().with_build("proj-u", build);

        let report = adapt_pack(
            &entries,
            &pins("1.20.1", "fabric", "0.15.0"),
            &pins("1.21.4", "fabric", "0.16.0"),
            &checker,
        )
        .await;

        assert_eq!(report.summary.adapted, 1);
        let entry = &report.entries[0];
        assert_eq!(entry.outcome, AdaptOutcome::Adapted);
        assert_eq!(entry.has_verifiable_hash, Some(false));
        assert!(entry
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("no verifiable hash")));
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("no verifiable hash")));
        let target = entry.target.as_ref().unwrap();
        assert!(target.sha512.is_none());
        assert!(target.sha1.is_none());
    }

    #[tokio::test]
    async fn mod_with_modrinth_provider_origin_and_no_modrinth_id_is_resolved() {
        let mut entry = test_mod("prov-1.0.jar", None, None, "provider");
        entry.provider = serde_json::from_value(serde_json::json!({
            "provider_id": "modrinth",
            "project_id": "prov-proj",
            "version_id": "v1"
        }))
        .unwrap();
        let build = target_build("prov-2.0.jar", "2.0");
        let checker = FakeChecker::new().with_build("prov-proj", build.clone());

        let report = adapt_pack(
            &[entry],
            &pins("1.20.1", "fabric", "0.15.0"),
            &pins("1.21.4", "fabric", "0.16.0"),
            &checker,
        )
        .await;

        assert_eq!(report.summary.adapted, 1);
        assert_eq!(report.entries[0].outcome, AdaptOutcome::Adapted);
        assert_eq!(report.entries[0].project_id.as_deref(), Some("prov-proj"));
        assert_eq!(report.entries[0].target.as_ref(), Some(&build));
    }
}

#[cfg(test)]
#[path = "pack_adapt_review_tests.rs"]
mod review_tests;
