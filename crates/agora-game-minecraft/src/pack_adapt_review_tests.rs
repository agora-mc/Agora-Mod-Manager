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

    fn with_no_build(mut self, project_id: &str) -> Self {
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

    fn with_empty_target(mut self, project_id: &str) -> Self {
        self.answers.insert(
            project_id.to_ascii_lowercase(),
            Ok(SupportInfo {
                has_target_build: true,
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

    fn calls(&self) -> Vec<(String, String, String, String)> {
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
            Some(Err(LauncherError::Generic { code, message })) => Err(LauncherError::Generic {
                code: code.clone(),
                message: message.clone(),
            }),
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

fn pins(mc: Option<&str>, loader: Option<&str>, lv: Option<&str>) -> PackPins {
    PackPins {
        minecraft: mc.map(str::to_string),
        loader: loader.map(str::to_string),
        loader_version: lv.map(str::to_string),
    }
}

fn valid_build(filename: &str, version: &str) -> TargetBuildInfo {
    TargetBuildInfo {
        version_id: format!("ver-{version}"),
        version_number: version.to_string(),
        filename: filename.to_string(),
        download_url: format!("https://cdn.modrinth.com/data/proj/versions/{filename}"),
        sha1: None,
        sha512: Some("ab".repeat(64)),
        size: Some(1024),
        is_prerelease: false,
    }
}

#[tokio::test]
async fn adapt_must_not_produce_adapted_entry_without_verifiable_hash() {
    let entries = vec![
        test_mod("nohash.jar", Some("proj-none"), None, "modrinth"),
        test_mod("badhex.jar", Some("proj-badhex"), None, "modrinth"),
    ];
    let mut no_hash = valid_build("nohash-2.0.jar", "2.0");
    no_hash.sha512 = None;
    no_hash.sha1 = None;

    let mut non_hex = valid_build("badhex-2.0.jar", "2.0");
    non_hex.sha512 = None;
    non_hex.sha1 = Some("z".repeat(40));

    let checker = FakeChecker::new()
        .with_build("proj-none", no_hash)
        .with_build("proj-badhex", non_hex);

    let report = adapt_pack(
        &entries,
        &pins(Some("1.20.1"), Some("fabric"), Some("0.15.0")),
        &pins(Some("1.21.4"), Some("fabric"), Some("0.16.0")),
        &checker,
    )
    .await;

    assert_eq!(report.summary.adapted, 2);
    for (entry, name) in report.entries.iter().zip(["nohash.jar", "badhex.jar"]) {
        assert_eq!(entry.outcome, AdaptOutcome::Adapted);
        assert_eq!(
            entry.has_verifiable_hash,
            Some(false),
            "{name} has no well-formed hex hash"
        );
        assert!(
            entry
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("no verifiable hash")),
            "expected no-verifiable-hash reason for {name}: {:?}",
            entry.reason
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains(name) && w.contains("no verifiable hash")),
            "expected report warning naming {name}: {:?}",
            report.warnings
        );
    }
}

#[tokio::test]
async fn adapt_same_mc_different_loader_must_not_skip_via_is_already_at_target_build() {
    let mut forge_mod = test_mod("jei-19.21.0.jar", Some("u6dXQBxK"), None, "modrinth");
    forge_mod.version = Some("19.21.0".into());
    let fabric_build = valid_build("jei-19.21.0.jar", "19.21.0");
    let checker = FakeChecker::new().with_build("u6dXQBxK", fabric_build.clone());

    let report = adapt_pack(
        &[forge_mod],
        &pins(Some("1.21.1"), Some("forge"), Some("52.0.0")),
        &pins(Some("1.21.1"), Some("fabric"), Some("0.16.10")),
        &checker,
    )
    .await;

    assert_eq!(
        report.entries[0].outcome,
        AdaptOutcome::Adapted,
        "same MC + different loader must adapt even when filename and version string match"
    );
    assert_eq!(report.entries[0].target.as_ref(), Some(&fabric_build));
    assert_eq!(report.summary.adapted, 1);
    assert_eq!(report.summary.unchanged, 0);
}

#[tokio::test]
async fn adapt_must_distinguish_no_build_network_error_and_empty_inputs() {
    let entries = vec![
        test_mod("nobuild.jar", Some("proj-none"), None, "modrinth"),
        test_mod("neterr.jar", Some("proj-err"), None, "modrinth"),
        test_mod("emptyres.jar", Some("proj-empty"), None, "modrinth"),
    ];
    let checker = FakeChecker::new()
        .with_no_build("proj-none")
        .with_error("proj-err", "ERR_NETWORK", "connection timed out")
        .with_empty_target("proj-empty");

    let report = adapt_pack(
        &entries,
        &pins(Some("1.20.1"), Some("fabric"), Some("0.15.0")),
        &pins(Some("1.21.4"), Some("fabric"), Some("0.16.0")),
        &checker,
    )
    .await;

    assert_eq!(report.entries[0].outcome, AdaptOutcome::Unavailable);
    assert!(report.entries[0].error_code.is_none());

    assert_eq!(report.entries[1].outcome, AdaptOutcome::Unknown);
    assert_eq!(report.entries[1].error_code.as_deref(), Some("ERR_NETWORK"));

    assert_eq!(report.entries[2].outcome, AdaptOutcome::Unknown);
    assert!(report.entries[2].error_code.is_none());

    // Empty pack returns an empty report.
    let empty_report = adapt_pack(
        &[],
        &pins(Some("1.20.1"), Some("fabric"), Some("0.15.0")),
        &pins(Some("1.21.4"), Some("fabric"), Some("0.16.0")),
        &FakeChecker::new(),
    )
    .await;
    assert!(empty_report.entries.is_empty());
    assert_eq!(empty_report.summary, AdaptSummary::default());
}

#[tokio::test]
async fn adapt_must_not_treat_empty_instance_loader_pin_as_vanilla_success() {
    let entries = vec![test_mod("a.jar", Some("proj-a"), None, "modrinth")];
    let checker = FakeChecker::new().with_build("proj-a", valid_build("a-2.0.jar", "2.0"));

    let report = adapt_pack(
        &entries,
        &pins(Some("1.20.1"), Some("fabric"), Some("0.15.0")),
        &pins(Some("1.21.4"), Some(""), None),
        &checker,
    )
    .await;

    assert!(
        checker.calls().is_empty(),
        "empty instance loader pin must not silently default to 'vanilla' and query Modrinth: {:?}",
        checker.calls()
    );
    assert_ne!(report.entries[0].outcome, AdaptOutcome::Adapted);
    assert_eq!(report.entries[0].outcome, AdaptOutcome::Unknown);
}

#[tokio::test]
async fn adapt_legacy_empty_content_type_must_be_resolved_as_mod() {
    // InstalledMod::content_type defaults to "mod" via serde (`models.rs:113`), so legacy
    // manifests omitting `content_type` never carry "" when deserialized.
    let legacy: InstalledMod = serde_json::from_value(serde_json::json!({
        "filename": "legacy.jar",
        "registry_id": null,
        "modrinth_id": "proj-legacy",
        "source": "modrinth",
        "version": "1.0.0",
        "sha256": "aa".repeat(32),
        "installed_at": "2026-01-01T00:00:00Z"
    }))
    .unwrap();
    assert_eq!(legacy.content_type, "mod");
    let expected = valid_build("legacy-2.0.jar", "2.0");
    let checker = FakeChecker::new().with_build("proj-legacy", expected.clone());

    let report = adapt_pack(
        &[legacy],
        &pins(Some("1.20.1"), Some("fabric"), Some("0.15.0")),
        &pins(Some("1.21.4"), Some("fabric"), Some("0.16.0")),
        &checker,
    )
    .await;

    assert_eq!(report.entries[0].outcome, AdaptOutcome::Adapted);
    assert_eq!(report.entries[0].target.as_ref(), Some(&expected));
}

#[tokio::test]
async fn adapt_vanilla_instance_pins_must_not_carry_loader_version() {
    let entries = vec![test_mod("a.jar", Some("proj-a"), None, "modrinth")];
    let report = adapt_pack(
        &entries,
        &pins(Some("1.21.4"), Some("vanilla"), None),
        &pins(Some("1.21.4"), Some("vanilla"), Some("0.16.10")),
        &FakeChecker::new(),
    )
    .await;

    assert!(
        report
            .adapted_to
            .loader_version
            .as_deref()
            .is_none_or(str::is_empty),
        "vanilla instance pins must not carry a loader_version: {:?}",
        report.adapted_to
    );
}
