use super::*;
use agora_core::game_load_order::Finding;

#[test]
fn a_steam_hand_off_is_reported_as_a_launch_with_a_notice() {
    let status = agora_core::game_discovery::steam::SteamLaunchStatus {
        app_id: "4242".into(),
        expected: "agora games wrap %command%".into(),
        configured: None,
        wrapper_present: false,
        files: Vec::new(),
        problems: Vec::new(),
        sandbox_warning: None,
        without_mods: false,
        plugin_warning: None,
        launcher: "fake steam".into(),
    };
    let reply = linux_launch::steam_launch_reply(&status);
    assert_eq!(reply.status, "launched");
    assert_eq!(reply.pid, None);
    assert!(reply.findings.is_empty());
    let notice = reply.notice.as_deref().expect("a notice for the hand-off");
    assert!(notice.contains("Steam was asked"));
    assert!(notice.contains("agora games wrap %command%"));
    // The owner ran Skyrim with SKSE and plugin mods through Steam + Proton on Ubuntu
    // (2026-12-05), so the Steam route no longer warns that Proton is untested. The
    // other-launcher route still does; that one has not been run.
    assert!(!notice.contains("has not been tested"));
}

#[test]
fn an_unmet_mod_framework_is_reported_and_does_not_stop_a_launch() {
    use agora_core::catalog_install::{
        CatalogEntryRef, FrameworkProblem, RequirementFinding, UnmetFramework,
    };
    let unmet = RequirementFinding::Unmet {
        needed_by: vec!["CrashLogger".into()],
        unmet: UnmetFramework {
            framework: "skse".into(),
            name: "Skyrim Script Extender".into(),
            min_version: None,
            problem: FrameworkProblem::Absent,
            catalog_entry: Some(CatalogEntryRef {
                id: "skse64".into(),
                name: "SKSE64".into(),
            }),
            message: String::new(),
        },
    };
    let finding = requirement_finding(&unmet);
    assert_eq!(finding.kind, "framework");
    assert!(!finding.blocks);
    assert_eq!(finding.title, "Skyrim Script Extender");
    assert!(finding
        .detail
        .starts_with("CrashLogger needs Skyrim Script Extender"));
    assert_eq!(
        finding.repair.as_deref(),
        Some("Install SKSE64 from \"Browse\".")
    );

    let unchecked = requirement_finding(&RequirementFinding::NotChecked {
        needed_by: vec!["CrashLogger".into()],
        reason: "the catalog is missing".into(),
    });
    assert!(!unchecked.blocks);
    assert!(unchecked.detail.contains("could not check"));
}
use agora_core::game_tools::{OutputFinding, OutputStatus};

fn runtime(version: &str) -> RuntimeIdentity {
    RuntimeIdentity {
        game: GameId::new("skyrim-se").expect("a valid game id"),
        store: StoreId::new("steam").expect("a valid store id"),
        version: version.to_string(),
        build: None,
    }
}

fn pinned_record(id: &str, version: &str) -> GameInstanceRecord {
    GameInstanceRecord {
        instance_id: id.to_string(),
        game: GameId::new("skyrim-se").expect("a valid game id"),
        name: "Grounded".to_string(),
        base: BaseReference::Pinned {
            id: "base-1".to_string(),
            runtime: runtime(version),
            mode: BaseMode::Linked,
        },
        created_at: "2026-10-01 10:00:00".to_string(),
        last_launched_at: None,
        build_outcome: None,
    }
}

fn manifest_for(
    record: &GameInstanceRecord,
    deployment: Option<DeployMode>,
) -> GameInstanceManifest {
    let mut manifest = GameInstanceManifest::new(
        record.game.clone(),
        record.instance_id.clone(),
        record.name.clone(),
        Some(runtime("1.6.1170")),
        record.base.clone(),
    );
    manifest.deployment = deployment;
    manifest
}

fn definition_with_launch(has_launch: bool) -> GameDefinition {
    let launch = if has_launch {
        serde_json::json!({
            "executable": { "root": "runtime", "path": "" },
            "arguments": [],
            "environment": {},
            "working_directory": { "root": "runtime", "path": "" }
        })
    } else {
        serde_json::Value::Null
    };
    serde_json::from_value(serde_json::json!({
        "id": "skyrim-se",
        "name": "Skyrim Special Edition",
        "stores": [],
        "version_sources": [],
        "deployment": "virtual_file_system",
        "content_rules": [],
        "framework_ids": [],
        "tool_ids": [],
        "launch": launch,
        "user_files": [],
        "save_paths": [],
        "linked_archive_patterns": []
    }))
    .expect("a game definition the core reads")
}

fn stats() -> PlayStats {
    PlayStats {
        total_play_ms: 7_200_000,
        last_played_at: Some("2026-10-02 09:00:00".into()),
    }
}

fn blocking_finding() -> CheckFinding {
    CheckFinding {
        kind: "framework",
        blocks: true,
        title: "t".into(),
        detail: "d".into(),
        why: "w".into(),
        repair: None,
        repair_base: None,
    }
}

fn warning_finding() -> CheckFinding {
    CheckFinding {
        blocks: false,
        ..blocking_finding()
    }
}

#[test]
fn a_declared_setting_warning_is_a_non_blocking_setting_finding() {
    let finding = diagnostic_finding(&agora_game_api::Diagnostic {
        code: "INI_SETTING".into(),
        message: "uGridsToLoad is 11; set it back to 5. (source: https://example.invalid)".into(),
        severity: agora_game_api::DiagnosticSeverity::Warning,
        repairs: Vec::new(),
    });
    assert_eq!(finding.kind, "setting");
    assert!(!finding.blocks);
    assert!(finding.detail.contains("uGridsToLoad is 11"));
}

/// The reply fixtures the Instances page's own tests parse, so the two ends cannot drift.
fn reply_fixture(name: &str) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../src/features/games/instances/fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} could not be read: {error}", path.display()));
    serde_json::from_str(&text).expect("the fixture is a JSON object")
}

/// A Steam install is the case that reads launch options and lists findings, including a
/// setting warning, which is a kind of its own.
#[test]
fn a_steam_install_replies_in_the_shape_the_instances_page_parses() {
    let status = agora_core::game_discovery::steam::SteamLaunchStatus {
        app_id: "489830".into(),
        expected: agora_core::game_discovery::steam::WRAPPER_TEXT.into(),
        configured: None,
        wrapper_present: false,
        files: vec![std::path::PathBuf::from(
            "/home/player/.steam/steam/userdata/12345678/config/localconfig.vdf",
        )],
        problems: Vec::new(),
        sandbox_warning: None,
        without_mods: false,
        plugin_warning: None,
        launcher: String::new(),
    };
    let findings = vec![diagnostic_finding(&agora_game_api::Diagnostic {
        code: "INI_SETTING".into(),
        message: "uGridsToLoad is 11, but this game version expects 5.".into(),
        severity: agora_game_api::DiagnosticSeverity::Warning,
        repairs: Vec::new(),
    })];
    let check = InstanceCheck {
        instance_id: "skyrim-se-1".into(),
        checked: true,
        status: status_for(&findings),
        findings,
        passed: vec![agora_core::game_instance::PassedCheck {
            kind: "framework",
            title: "Script extender".into(),
            detail: "Found skse64_1_5_97.dll, which matches this game version.".into(),
        }],
    };

    let fixture = reply_fixture("steam-install.json");
    assert_eq!(
        serde_json::to_value(linux_launch::steam_launch_info(&status))
            .expect("the reply serializes"),
        fixture["steamStatus"],
    );
    assert_eq!(
        serde_json::to_value(check).expect("the reply serializes"),
        fixture["check"],
    );
}

/// A `games folder add` install is not in Steam and has nothing pinned, so there are no launch
/// options to read and no check to run.
#[test]
fn a_folder_install_replies_in_the_shape_the_instances_page_parses() {
    let check = InstanceCheck {
        instance_id: "skyrim-se-2".into(),
        checked: false,
        status: status_for(&[]),
        findings: Vec::new(),
        passed: Vec::new(),
    };

    let fixture = reply_fixture("folder-install.json");
    assert_eq!(
        serde_json::to_value(linux_launch::no_steam_launch_options())
            .expect("the reply serializes"),
        fixture["steamStatus"],
    );
    assert_eq!(
        serde_json::to_value(check).expect("the reply serializes"),
        fixture["check"],
    );
}

fn wrong_version(found: Vec<&str>) -> RuntimeFileFinding {
    RuntimeFileFinding {
        rule_id: "skse".into(),
        rule_name: "Script extender".into(),
        expected: "skse64_1_6_1170.dll".into(),
        found: found.into_iter().map(str::to_string).collect(),
        repair: "Install the matching extender.".into(),
        repair_from_source: false,
        required_total: None,
        problem: RuntimeFileProblem::WrongVersion,
    }
}

#[test]
fn deployment_words_parse_in_any_case_and_auto_means_no_choice() {
    assert_eq!(parse_deployment("auto").expect("auto parses"), None);
    assert_eq!(parse_deployment(" Auto ").expect("auto parses"), None);
    assert_eq!(
        parse_deployment(" Virtual ").expect("virtual parses"),
        Some(DeployMode::Virtual)
    );
    assert_eq!(
        parse_deployment("LINKS").expect("links parses"),
        Some(DeployMode::Links)
    );
    assert_eq!(
        parse_deployment("copies").expect("copies parses"),
        Some(DeployMode::Copies)
    );
}

#[test]
fn hostile_deployment_words_are_refused_with_a_reason() {
    for word in [
        "",
        "   ",
        "vfs",
        "virtual;links",
        "auto virtual",
        "copies\u{0}",
        "../links",
    ] {
        let error = parse_deployment(word).expect_err("a word that is not a mode is refused");
        assert_eq!(error.code, INVALID_REQUEST, "for {word:?}");
        assert!(
            error
                .message
                .contains("automatic, virtual, links or copies"),
            "for {word:?}"
        );
    }
}

#[test]
fn base_mode_accepts_linked_and_copied_only() {
    assert_eq!(
        parse_base_mode("Linked").expect("linked parses"),
        BaseMode::Linked
    );
    assert_eq!(
        parse_base_mode("copied").expect("copied parses"),
        BaseMode::Copied
    );
    for word in ["", "both", "linked copied", "link"] {
        let error = parse_base_mode(word).expect_err("an unknown base mode is refused");
        assert_eq!(error.code, INVALID_REQUEST, "for {word:?}");
    }
}

#[test]
fn a_name_is_trimmed_and_a_blank_one_is_refused() {
    assert_eq!(clean_name("  My Skyrim  ").expect("a name"), "My Skyrim");
    assert_eq!(
        clean_name("Skyrim ✨").expect("a name with emoji"),
        "Skyrim ✨"
    );
    for blank in ["", "   ", "\t\n", "\u{00a0}"] {
        let error = clean_name(blank).expect_err("a blank name is refused");
        assert_eq!(error.code, INVALID_REQUEST, "for {blank:?}");
    }
}

#[test]
fn game_ids_refuse_blank_and_minecraft() {
    assert_eq!(
        parse_game_id("skyrim-se").expect("a game").as_str(),
        "skyrim-se"
    );
    for bad in ["", "   ", "minecraft"] {
        let error = parse_game_id(bad).expect_err("not a generic game");
        assert_eq!(error.code, INVALID_REQUEST, "for {bad:?}");
    }
}

#[test]
fn core_refusals_keep_the_codes_the_page_branches_on() {
    let not_found_error = map_error(InstanceError::NotFound("grounded-1".into()));
    assert_eq!(not_found_error.code, INSTANCE_NOT_FOUND);
    assert!(not_found_error.message.contains("grounded-1"));

    let minecraft = map_error(InstanceError::MinecraftInstance("mc-1".into()));
    assert_eq!(minecraft.code, MINECRAFT_INSTANCE);

    let unknown = map_error(InstanceError::RuntimeUnidentified(vec![
        "no version file".into()
    ]));
    assert_eq!(unknown.code, RUNTIME_UNKNOWN);
    assert!(unknown.message.contains("no version file"));

    let other = map_error(InstanceError::Other("disk full".into()));
    assert_eq!(other.code, CORE_FAILED);
    assert!(other.message.contains("disk full"));
}

#[test]
fn a_game_package_diagnostic_is_a_finding_and_only_an_error_blocks() {
    let diagnostic = agora_game_api::Diagnostic {
        code: "CE_SKSE_PLUGIN_OTHER_GAME_VERSION".to_string(),
        message: "'example.dll': Example was built for another game version.".to_string(),
        severity: agora_game_api::DiagnosticSeverity::Warning,
        repairs: vec!["Update it.".to_string()],
    };
    let shown = diagnostic_finding(&diagnostic);
    assert_eq!(shown.kind, "diagnostic");
    assert!(!shown.blocks);
    assert!(shown.detail.contains("built for another game version"));
    assert_eq!(shown.repair.as_deref(), Some("Update it."));

    let error = agora_game_api::Diagnostic {
        severity: agora_game_api::DiagnosticSeverity::Error,
        ..diagnostic
    };
    assert!(diagnostic_finding(&error).blocks);
}

#[test]
fn a_check_is_findings_only_when_a_finding_blocks() {
    assert_eq!(status_for(&[]), "ok");
    assert_eq!(status_for(&[warning_finding()]), "warnings");
    assert_eq!(
        status_for(&[warning_finding(), blocking_finding()]),
        "findings"
    );
}

#[test]
fn a_framework_built_for_another_version_blocks_and_says_what_it_found() {
    let blocking = framework_finding(&wrong_version(vec!["skse64_1_5_97.dll"]));
    assert_eq!(blocking.kind, "framework");
    assert!(blocking.blocks);
    assert!(blocking.detail.contains("skse64_1_6_1170.dll"));
    assert!(blocking.detail.contains("skse64_1_5_97.dll"));
    assert_eq!(
        blocking.repair.as_deref(),
        Some("Install the matching extender.")
    );

    let empty = framework_finding(&wrong_version(Vec::new()));
    assert!(empty.detail.contains("no file of its family"));
}

#[test]
fn a_rule_that_cannot_be_checked_only_warns() {
    let finding = RuntimeFileFinding {
        problem: RuntimeFileProblem::CannotCheck {
            reason: "bad template".into(),
        },
        repair: "   ".into(),
        ..wrong_version(Vec::new())
    };
    let shown = framework_finding(&finding);
    assert!(
        !shown.blocks,
        "a definition bug is a warning, not a refusal"
    );
    assert!(shown.detail.contains("bad template"));
    assert_eq!(shown.repair, None, "a blank repair is no repair");
}

#[test]
fn a_framework_missing_required_files_only_warns_and_names_them() {
    let finding = RuntimeFileFinding {
        found: vec!["Data/Scripts/SKSE.pex".into()],
        problem: RuntimeFileProblem::MissingFiles,
        ..wrong_version(Vec::new())
    };
    let shown = framework_finding(&finding);
    assert!(
        !shown.blocks,
        "missing framework files never block a launch"
    );
    assert!(
        shown
            .detail
            .contains("is installed, but 1 of its 1 script files is missing"),
        "{}",
        shown.detail
    );
    assert!(shown.detail.contains("SKSE.pex"));
}

#[test]
fn only_refusing_plugin_findings_block() {
    let cycle = load_order_finding(&Finding::MasterCycle {
        plugins: vec!["a.esm".into(), "b.esm".into()],
    });
    assert!(cycle.blocks);
    let unreadable = load_order_finding(&Finding::ListLevel {
        message: "'c.esp' has a header that cannot be read: truncated".into(),
        items: vec!["c.esp".into()],
        refuses: false,
        fix: None,
    });
    assert!(
        !unreadable.blocks,
        "a header that cannot be read is a warning"
    );
    assert_eq!(unreadable.kind, "load_order");
}

#[test]
fn an_inactive_master_repair_says_to_enable_it_not_sort() {
    let inactive = load_order_finding(&Finding::MasterNotEarlier {
        plugin: "Patch.esp".into(),
        master: "Base.esm".into(),
        problem: agora_core::game_load_order::MasterProblem::Inactive,
        movable: false,
    });
    let repair = inactive.repair.as_deref().unwrap_or_default();
    assert!(repair.contains("enable 'Base.esm'"), "{repair}");
    assert!(!repair.contains("choose Sort"), "{repair}");

    let late = load_order_finding(&Finding::MasterNotEarlier {
        plugin: "Patch.esp".into(),
        master: "Base.esm".into(),
        problem: agora_core::game_load_order::MasterProblem::Later,
        movable: true,
    });
    assert!(
        late.repair
            .as_deref()
            .unwrap_or_default()
            .contains("choose Sort"),
        "{:?}",
        late.repair
    );
}

#[test]
fn tool_output_never_blocks_a_launch() {
    let stale = tool_finding(&OutputFinding {
        tool: "Nemesis".into(),
        generation: "gen-3".into(),
        status: OutputStatus::Stale,
        message: "Nemesis output is older than the mods".into(),
    });
    assert!(!stale.blocks);
    assert_eq!(stale.kind, "tool");
    assert_eq!(stale.title, "Nemesis");
}

#[test]
fn a_session_only_counts_as_running_for_its_own_instance() {
    let session = |instance: &str, running: bool| SessionStatus {
        instance: instance.to_string(),
        running,
        files: Vec::new(),
    };
    assert!(
        !running_from_session(None, "grounded-1"),
        "no session is not running"
    );
    assert!(!running_from_session(
        Some(session("other", true)),
        "grounded-1"
    ));
    assert!(!running_from_session(
        Some(session("grounded-1", false)),
        "grounded-1"
    ));
    assert!(running_from_session(
        Some(session("grounded-1", true)),
        "grounded-1"
    ));
}

#[test]
fn every_base_problem_kind_has_its_own_plain_words() {
    let texts = [
        problem_text(&ProblemKind::Missing),
        problem_text(&ProblemKind::SizeChanged {
            expected: 10,
            actual: 12,
        }),
        problem_text(&ProblemKind::ContentChanged),
        problem_text(&ProblemKind::Unexpected),
    ];
    for (i, text) in texts.iter().enumerate() {
        assert!(!text.is_empty());
        for other in &texts[i + 1..] {
            assert_ne!(text, other);
        }
    }
    assert!(problem_text(&ProblemKind::SizeChanged {
        expected: 10,
        actual: 12
    })
    .contains("expected 10"));
}

#[test]
fn a_card_shows_the_pinned_runtime_and_automatic_deployment() {
    let record = pinned_record("grounded-1", "1.6.1170");
    let manifest = manifest_for(&record, None);
    let definition = definition_with_launch(true);
    let card = card_for(&definition, &record, &manifest, &stats(), false, true);
    assert!(card.pinned);
    assert_eq!(card.store.as_deref(), Some("steam"));
    assert_eq!(card.version.as_deref(), Some("1.6.1170"));
    assert_eq!(card.deployment, None, "no choice recorded means automatic");
    assert!(!card.running);
    assert_eq!(card.play_time_ms, 7_200_000);
    assert_eq!(card.last_played_at.as_deref(), Some("2026-10-02 09:00:00"));

    let chosen = card_for(
        &definition,
        &record,
        &manifest_for(&record, Some(DeployMode::Links)),
        &stats(),
        true,
        true,
    );
    assert_eq!(chosen.deployment.as_deref(), Some("links"));
    assert!(chosen.running);
}

#[test]
fn capabilities_follow_the_game_and_this_instance() {
    let record = pinned_record("grounded-1", "1.6.1170");
    let manifest = manifest_for(&record, None);

    let full = capabilities_for(&definition_with_launch(true), &record, &manifest, true);
    assert!(full.launch && full.stop && full.rename && full.clone && full.trash);
    assert!(full.open_folder && full.play_time);

    // A game with no launch recipe cannot be launched; a missing folder cannot be opened.
    let no_launch = capabilities_for(&definition_with_launch(false), &record, &manifest, false);
    assert!(!no_launch.launch);
    assert!(!no_launch.open_folder);
    assert!(no_launch.clone, "cloning does not need a launch recipe");

    // No store is known, so there is no session to find and nothing to stop.
    let mut bare = record.clone();
    bare.base = BaseReference::Unpinned {
        install: agora_game_api::InstallId::new("steam:489830").expect("an install id"),
        reason: "test".into(),
    };
    let mut no_runtime = manifest.clone();
    no_runtime.runtime_identity = None;
    let unknown_store = capabilities_for(&definition_with_launch(true), &bare, &no_runtime, true);
    assert!(!unknown_store.stop);
}

#[test]
fn a_reused_base_is_told_apart_from_a_fresh_build() {
    assert!(!reused_base(None), "an unpinned instance built no base");
    let manifest: agora_core::game_base::BaseManifest = serde_json::from_value(serde_json::json!({
        "manifest_version": 1,
        "base_id": "skyrim-se_steam_1.6.1170",
        "runtime": { "game": "skyrim-se", "store": "steam", "version": "1.6.1170", "build": null },
        "mode": "linked",
        "source_install": "steam-489830",
        "source_location": "D:/Games/Skyrim Special Edition",
        "location": "D:/Agora/bases/skyrim-se",
        "created_unix_ms": 0,
        "files": [],
        "skipped": []
    }))
    .expect("a base manifest in the shape the core writes");
    assert!(reused_base(Some(&BuildOutcome::Existing(manifest.clone()))));
    assert!(!reused_base(Some(&BuildOutcome::Built {
        manifest,
        linked_bytes: 0,
        copied_bytes: 0,
    })));
}

#[test]
fn the_exit_event_uses_the_page_field_names() {
    let value = serde_json::to_value(InstanceExited {
        instance_id: "grounded-1".into(),
        restore_error: Some("hash mismatch".into()),
    })
    .expect("the event serializes");
    assert_eq!(value["instanceId"], "grounded-1");
    assert_eq!(value["restoreError"], "hash mismatch");
}

/// The page (`features/games/instances/api.ts`) reads these names. A renamed field fails here
/// before it becomes a page that quietly shows nothing.
#[test]
fn the_replies_use_the_names_the_page_reads() {
    let record = pinned_record("grounded-1", "1.6.1170");
    let definition = definition_with_launch(true);
    let card = serde_json::to_value(card_for(
        &definition,
        &record,
        &manifest_for(&record, None),
        &stats(),
        false,
        true,
    ))
    .expect("a card serializes");
    for key in [
        "instanceId",
        "gameId",
        "name",
        "store",
        "version",
        "pinned",
        "deployment",
        "lastLaunchedAt",
        "createdAt",
        "lastPlayedAt",
        "playTimeMs",
        "running",
        "capabilities",
    ] {
        assert!(card.get(key).is_some(), "card is missing {key}");
    }
    for key in [
        "launch",
        "stop",
        "rename",
        "clone",
        "trash",
        "openFolder",
        "playTime",
    ] {
        assert!(
            card["capabilities"].get(key).is_some(),
            "capabilities are missing {key}"
        );
    }

    let finding = serde_json::to_value(framework_finding(&wrong_version(Vec::new())))
        .expect("a finding serializes");
    for key in ["kind", "blocks", "title", "detail", "why", "repair"] {
        assert!(finding.get(key).is_some(), "finding is missing {key}");
    }

    let reply = serde_json::to_value(refused(Vec::new())).expect("a reply serializes");
    for key in [
        "status",
        "pid",
        "deployment",
        "notice",
        "findings",
        "reason",
        "next",
    ] {
        assert!(reply.get(key).is_some(), "launch reply is missing {key}");
    }
    assert_eq!(reply["status"], "refused");
}

#[test]
fn a_refused_launch_names_what_stopped_it() {
    let reply = refused(vec![framework_finding(&wrong_version(Vec::new()))]);
    assert_eq!(reply.status, "refused");
    assert_eq!(reply.pid, None);
    assert_eq!(status_for(&reply.findings), "findings");

    let base = base_finding(
        &BaseProblem {
            path: "Data/Skyrim.esm".into(),
            kind: ProblemKind::ContentChanged,
            linked_to_store: true,
        },
        true,
    );
    assert!(base.blocks);
    assert!(base.detail.contains("Data/Skyrim.esm"));
    assert!(base.detail.contains("store install changed too"));
}

#[test]
fn a_vfs_failure_asks_and_names_the_next_rung_without_starting_anything() {
    let reply = vfs_question("the driver is missing".into(), Some(DeployMode::Links));
    assert_eq!(reply.status, "vfs_unavailable");
    assert_eq!(reply.pid, None);
    assert_eq!(reply.next.as_deref(), Some("links"));
    assert_eq!(reply.reason.as_deref(), Some("the driver is missing"));
    assert!(reply.findings.is_empty());
}

/// The two replies the instance pages parse are pinned by fixtures both sides read
/// (`desktop/src/features/games/instances/fixtures/instance-list.json` and
/// `instance-detail.json`): these tests serialize a real reply and compare it with the file, and
/// the TypeScript tests feed the same files to `listGameInstances` and `getGameInstance`. Both
/// pages reject a reply whose shape they do not know, so a field either side changes alone fails
/// here first.
fn pinned_fixture(name: &str) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../src/features/games/instances/fixtures")
        .join(name);
    serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} could not be read: {error}", path.display())),
    )
    .expect("the fixture is JSON")
}

fn pinned_capabilities() -> InstanceCapabilities {
    InstanceCapabilities {
        launch: true,
        stop: false,
        rename: true,
        clone: true,
        trash: true,
        open_folder: true,
        play_time: true,
    }
}

#[test]
fn the_instance_list_replies_in_the_shape_the_tab_parses() {
    let list = InstanceList {
        instances: vec![InstanceCard {
            instance_id: "sky-1".into(),
            game_id: "skyrim-se".into(),
            name: "Skyrim One".into(),
            store: Some("steam".into()),
            version: Some("1.6.1170".into()),
            pinned: true,
            deployment: Some("virtual".into()),
            last_launched_at: Some("2026-11-30T18:00:00Z".into()),
            created_at: "2026-11-01 09:00:00".into(),
            last_played_at: None,
            play_time_ms: 7_200_000,
            running: false,
            capabilities: pinned_capabilities(),
        }],
    };
    assert_eq!(
        serde_json::to_value(list).expect("the reply serializes"),
        pinned_fixture("instance-list.json")
    );
}

#[test]
fn the_instance_page_header_replies_in_the_shape_the_page_parses() {
    let detail = InstanceDetail {
        instance_id: "sky-1".into(),
        game_id: "skyrim-se".into(),
        game_name: "Skyrim Special Edition".into(),
        name: "Skyrim One".into(),
        pinned: true,
        store: Some("steam".into()),
        version: Some("1.6.1170".into()),
        build: None,
        base_id: Some("base-sky-1".into()),
        install_id: None,
        unpinned_reason: None,
        deployment: Some("virtual".into()),
        saves: "shared".into(),
        created_at: "2026-11-01 09:00:00".into(),
        last_launched_at: Some("2026-11-30T18:00:00Z".into()),
        last_played_at: None,
        play_time_ms: 7_200_000,
        running: false,
        capabilities: pinned_capabilities(),
    };
    assert_eq!(
        serde_json::to_value(detail).expect("the reply serializes"),
        pinned_fixture("instance-detail.json")
    );
}

/// The last launch through the wrapper, as the Instances page shows it: one line and the run's own
/// log entry. Both outcomes have a fixture, and the page's TypeScript test parses the same files, so
/// a field one side adds without the other fails one of the two.
#[test]
fn the_last_wrap_reply_is_the_shape_the_instances_page_parses() {
    let mounted = LastWrap {
        retry: None,
        supported: true,
        at: Some("2026-12-03T19:20:00Z".into()),
        started_only: false,
        mods_applied: true,
        mechanism: "kernel overlayfs with userxattr".into(),
        note: None,
        entry: Some("2026-12-03T19:20:00Z agora games wrap\n  command: SkyrimSE.exe, 1 argument(s)\n  arguments: -test\n  instance: 'skyrim-se-1', a pending launch from 2s ago\n  route: Steam store app\n  loader: 'skse': SKSE is installed, so the game starts through its loader\n  result: view mounted (kernel overlayfs with userxattr)\n  exit: 0\n".into()),
    };
    assert_eq!(
        serde_json::to_value(&mounted).expect("the reply serializes"),
        reply_fixture("last-wrap.json")
    );

    let untouched = LastWrap {
        retry: None,
        supported: true,
        at: Some("2026-12-03T19:40:00Z".into()),
        started_only: false,
        mods_applied: false,
        mechanism: "untouched".into(),
        note: Some("no pending launch and no default instance for this game".into()),
        entry: Some("2026-12-03T19:40:00Z agora games wrap\n  command: SkyrimSE.exe, 1 argument(s)\n  arguments: -test\n  instance: none, no pending launch and no default instance for this game\n  result: ran untouched: no pending launch and no default instance for this game\n  exit: 0\n".into()),
    };
    assert_eq!(
        serde_json::to_value(&untouched).expect("the reply serializes"),
        reply_fixture("last-wrap-without-mods.json")
    );

    // A run the wrapper started and has not ended: the page says so instead of showing an older
    // run's outcome or claiming the mods were shown.
    let started = LastWrap {
        retry: None,
        supported: true,
        at: Some("2026-12-03T19:50:00Z".into()),
        started_only: true,
        mods_applied: false,
        mechanism: String::new(),
        note: None,
        entry: Some("2026-12-03T19:50:00Z agora games wrap\n  command: SkyrimSE.exe, 1 argument(s)\n  arguments: -test\n  instance: 'skyrim-se-1', a pending launch from 2s ago\n  route: Steam store app\n  loader: 'skse': SKSE is installed, so the game starts through its loader\n".into()),
    };
    assert_eq!(
        serde_json::to_value(&started).expect("the reply serializes"),
        reply_fixture("last-wrap-started.json")
    );

    // Off Linux there is nothing to show, and the page hides the line on this flag alone.
    assert_eq!(
        serde_json::to_value(LastWrap::not_on_this_platform()).expect("the reply serializes"),
        serde_json::json!({
            "supported": false,
            "at": null,
            "startedOnly": false,
            "modsApplied": true,
            "mechanism": "",
            "note": null,
            "entry": null,
        })
    );
}
