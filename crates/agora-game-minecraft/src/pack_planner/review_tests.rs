use super::tests::{entry, file, member, remove, update, Fixture, CONFIG};
use super::*;
use crate::health::dependency_ops::{
    DependencyDecl, DependencyImportance, DependencySource, VersionGrammar,
};

#[test]
fn remove_silently_deletes_player_modified_and_disabled_pack_mods() {
    for disabled in [false, true] {
        let mut fixture = Fixture::default();
        let shipped = entry("shared", "1");
        fixture.add_member(
            member("a", std::slice::from_ref(&shipped), vec![]),
            vec![shipped.clone()],
        );
        let mut live = shipped.clone();
        if disabled {
            live.enabled = false;
        } else {
            live.sha256 = "shared-edited".into();
        }
        fixture.install(live, true);

        let plan = fixture.plan(remove("a"), &ReviewChoices::default());
        let expected_path = if disabled {
            "mods/shared-1.jar.disabled"
        } else {
            "mods/shared-1.jar"
        };
        let expected_hash = if disabled {
            "shared-1"
        } else {
            "shared-edited"
        };

        assert_eq!(
            plan.files.get(expected_path).map(|f| f.sha256.as_str()),
            Some(expected_hash),
            "player change (disabled={disabled}) must survive Remove by default"
        );
        assert!(
            matches!(
                plan.decisions.first(),
                Some(Decision::Version {
                    reason: VersionReason::ModifiedVsRemoved,
                    default: Some(hash),
                    options,
                    ..
                }) if hash == expected_hash && options.contains(&None)
            ),
            "Remove must ask ModifiedVsRemoved for player-modified/disabled mod (disabled={disabled})"
        );
    }
}

#[test]
fn project_id_without_provider_falls_back_to_hash_and_undoes_deletion() {
    let mut fixture = Fixture::default();
    let old = entry("shared", "1");
    // v1 baseline omits `provider`; `member_entries` is empty as CurrentState allows,
    // and the player deleted the mod from disk and manifest.
    let old_member = member("a", std::slice::from_ref(&old), vec![]);
    assert_eq!(old_member.baseline[0].provider, None);
    fixture.state.members.push(old_member);

    let new = entry("shared", "2");
    let plan = fixture.plan(
        update(member("a", std::slice::from_ref(&new), vec![]), vec![new]),
        &ReviewChoices::default(),
    );
    assert!(
        plan.entries.is_empty(),
        "deleted mod must not be silently reinstalled on update"
    );
    assert!(
        !plan.files.contains_key("mods/shared-2.jar"),
        "mods/shared-2.jar must stay absent by default"
    );
    assert!(matches!(
        plan.decisions.first(),
        Some(Decision::Version {
            reason: VersionReason::RemovedVsModified,
            default: None,
            ..
        })
    ));
}

#[test]
fn identical_bytes_under_two_filenames_drops_players_own_mod() {
    let mut fixture = Fixture::default();
    let mut pack_mod = entry("packonly", "1");
    pack_mod.registry_id = None;
    pack_mod.mod_jar_id = None;
    pack_mod.filename = "a-pack.jar".into();
    pack_mod.sha256 = "identical-bytes".into();

    let mut player_mod = pack_mod.clone();
    player_mod.filename = "z-player.jar".into();

    fixture.add_member(
        member("a", &[], vec![file("mods/a-pack.jar", "identical-bytes")]),
        vec![pack_mod.clone()],
    );
    fixture.install(pack_mod, true);
    fixture.install(player_mod, false);

    let plan = fixture.plan(remove("a"), &ReviewChoices::default());
    assert_eq!(
        plan.files
            .get("mods/z-player.jar")
            .map(|f| f.sha256.as_str()),
        Some("identical-bytes"),
        "player's own mod sharing bytes with a pack mod must not be deleted"
    );
    assert!(
        plan.entries
            .iter()
            .any(|e| e.filename == "z-player.jar" && !e.pack_managed),
        "player's own entry must remain in manifest"
    );
}

#[test]
fn removed_member_override_uses_dead_member_instead_of_unavailable() {
    let mut fixture = Fixture::default();
    let v1 = entry("shared", "1");
    let v2 = entry("shared", "2");
    fixture.add_member(
        member("a", std::slice::from_ref(&v1), vec![]),
        vec![v1.clone()],
    );
    fixture.add_member(member("b", std::slice::from_ref(&v2), vec![]), vec![v2]);
    fixture.install(v1, true);
    fixture.state.overrides.insert(
        content_identity(&entry("shared", "1")).record_key(),
        PlayerOverride {
            version_id: "sha256:shared-2".into(),
            declined_members: BTreeSet::from(["a".into()]),
        },
    );

    // Removing `b` means no remaining member ships `shared-2`, and it is not on disk or displaced.
    let plan = fixture.plan(remove("b"), &ReviewChoices::default());
    assert!(
        !matches!(
            plan.files.get("mods/shared-2.jar").map(|f| &f.source),
            Some(FileSource::Member { member_id, .. }) if member_id == "b"
        ),
        "must not source file from removed member `b`"
    );
    assert!(
        plan.issues
            .iter()
            .any(|issue| matches!(issue, Issue::MissingOverride { .. })),
        "missing override version must emit MissingOverride"
    );
    assert!(matches!(
        plan.decisions.first(),
        Some(Decision::Version {
            reason: VersionReason::OverrideUnavailable,
            ..
        })
    ));
}

#[test]
fn case_only_path_difference_skips_file_conflict_on_windows() {
    let mut fixture = Fixture::default();
    fixture
        .inventory
        .insert("config/example.toml".into(), "player".into());

    let plan = fixture.plan(
        Change::Add {
            member: member("a", &[], vec![file("config/Example.toml", "pack")]),
            entries: vec![],
        },
        &ReviewChoices::default(),
    );

    assert!(
        plan.decisions.iter().any(|decision| matches!(
            decision,
            Decision::File {
                reason: ConflictKind::AddedVsAdded,
                default: Some(hash),
                ..
            } if hash == "player"
        )),
        "case-only path collision must ask the player and default to player's file"
    );
    assert!(
        !(plan.files.contains_key("config/example.toml")
            && plan.files.contains_key("config/Example.toml")),
        "must not emit two case-colliding paths that overwrite each other on Windows"
    );
}

#[test]
fn untracked_content_at_pack_destination_fails_with_path_collision() {
    let mut fixture = Fixture::default();
    fixture.inventory.insert(
        "shaderpacks/complementary.zip".into(),
        "player-shader".into(),
    );

    let mut pack_shader = entry("complementary", "1");
    pack_shader.content_type = "shader".into();
    pack_shader.filename = "complementary.zip".into();
    pack_shader.mod_jar_id = None;
    pack_shader.sha256 = "pack-shader".into();

    let plan = fixture.plan(
        Change::Add {
            member: member("a", std::slice::from_ref(&pack_shader), vec![]),
            entries: vec![pack_shader],
        },
        &ReviewChoices::default(),
    );

    assert!(
        plan.decisions.iter().any(|decision| matches!(
            decision,
            Decision::PathCollision { path, default: Some(version), options, .. }
                if path == "shaderpacks/complementary.zip"
                    && version.sha256 == "player-shader"
                    && options.contains(&None)
                    && options.iter().flatten().any(|option| option.sha256 == "pack-shader")
        )),
        "the collision must offer both versions and absence, with the installed shader as default"
    );
    assert!(
        plan.applicable,
        "plan with a default choice keeping player's shader should be applicable"
    );
    assert_eq!(
        plan.files
            .get("shaderpacks/complementary.zip")
            .map(|f| f.sha256.as_str()),
        Some("player-shader")
    );
}

#[test]
fn empty_baseline_silently_replaces_installed_pack_mod() {
    let mut fixture = Fixture::default();
    let mut v1 = entry("shared", "1");
    let mut v2 = entry("shared", "2");
    for artifact in [&mut v1, &mut v2] {
        artifact.registry_id = None;
        artifact.modrinth_id = Some("shared".into());
    }
    // Legacy base member with empty baseline: cannot distinguish untouched pack mod from player edit.
    fixture.add_member(member("base", &[], vec![]), vec![]);
    fixture.install(v1, true);

    let plan = fixture.plan(
        update(member("base", std::slice::from_ref(&v2), vec![]), vec![v2]),
        &ReviewChoices::default(),
    );

    assert_eq!(
        plan.entries.first().map(|e| e.sha256.as_str()),
        Some("shared-1"),
        "without a baseline, installed version must be kept by default"
    );
    assert!(
        matches!(
            plan.decisions.first(),
            Some(Decision::Version {
                default: Some(hash),
                ..
            }) if hash == "shared-1"
        ),
        "must ask before replacing an installed mod when baseline is empty"
    );
}

#[test]
fn lookalike_with_jar_metadata_only_skips_same_mod() {
    let mut fixture = Fixture::default();
    let mut manual = entry("manual", "1");
    manual.registry_id = None;
    manual.mod_jar_id = None;
    fixture.metadata.insert(
        manual.sha256.clone(),
        JarDeps {
            mod_jar_id: Some("shared".into()),
            ..JarDeps::default()
        },
    );
    fixture.install(manual, false);

    let mut pack_mod = entry("pack", "1");
    pack_mod.mod_jar_id = Some("shared".into());

    let choices = ReviewChoices {
        apply_anyway: true,
        ..ReviewChoices::default()
    };
    let plan = fixture.plan(
        Change::Add {
            member: member("a", std::slice::from_ref(&pack_mod), vec![]),
            entries: vec![pack_mod],
        },
        &choices,
    );

    assert!(
        !plan.applicable,
        "unanswered SameMod from jar_metadata must block even when apply_anyway is set"
    );
    assert!(plan.decisions.iter().any(|decision| matches!(
        decision,
        Decision::SameMod { primary_id, .. } if primary_id == "shared"
    )));
}

#[test]
fn loader_alias_dep_violation_not_marked_broken() {
    let mut fixture = Fixture::default();
    let player = entry("player", "1");
    fixture.metadata.insert(
        player.sha256.clone(),
        JarDeps {
            dependency_decls: vec![DependencyDecl {
                declaring_mod_id: Some("player".into()),
                target_id: "fabric_loader".into(),
                version_ranges: vec![">=0.99.0".into()],
                importance: DependencyImportance::Required,
                grammar: VersionGrammar::Fabric,
                source: DependencySource::FabricDepends,
            }],
            ..JarDeps::default()
        },
    );
    fixture.install(player, false);

    let plan = fixture.plan(
        Change::Add {
            member: member("a", &[], vec![]),
            entries: vec![],
        },
        &ReviewChoices::default(),
    );

    assert!(
        plan.broken,
        "unsatisfied fabric_loader range must mark plan broken"
    );
    assert!(!plan.applicable);
    assert!(plan.issues.iter().any(|issue| matches!(
        issue,
        Issue::RequiredDependency {
            dependency,
            wrong_version: true,
            ..
        } if dependency == "fabric_loader"
    )));
}

#[test]
fn player_edit_matching_added_member_bytes_lost_on_remove() {
    let mut fixture = Fixture::default();
    fixture.add_member(member("a", &[], vec![file(CONFIG, "a")]), vec![]);
    fixture.inventory.insert(CONFIG.into(), "edit".into());

    let add_b = fixture.plan(
        Change::Add {
            member: member("b", &[], vec![file(CONFIG, "edit")]),
            entries: vec![],
        },
        &ReviewChoices::default(),
    );
    fixture.apply_preview(add_b);

    let remove_b = fixture.plan(remove("b"), &ReviewChoices::default());
    assert_eq!(
        remove_b.files.get(CONFIG).map(|f| f.sha256.as_str()),
        Some("edit"),
        "player edit to a's config must not be silently overwritten by a when b is removed"
    );
}
