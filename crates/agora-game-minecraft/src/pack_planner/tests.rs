use super::*;
use crate::pack_inventory::pack_state::{BaselineFile, PackRevision, PackSource};

pub(super) fn entry(project: &str, version: &str) -> InstalledMod {
    serde_json::from_value(serde_json::json!({
        "filename": format!("{project}-{version}.jar"),
        "registry_id": project,
        "version": version,
        "sha256": format!("{project}-{}", version.replace('.', "-")),
        "source": "registry",
        "installed_at": "",
        "mod_jar_id": project,
    }))
    .unwrap()
}

pub(super) fn file(path: &str, hash: &str) -> BaselineFile {
    serde_json::from_value(serde_json::json!({
        "path": path,
        "sha256": hash,
        "size": 0,
    }))
    .unwrap()
}

pub(super) fn member(id: &str, entries: &[InstalledMod], files: Vec<BaselineFile>) -> PackMember {
    PackMember {
        member_id: id.into(),
        role: if id == "base" {
            PackRole::Base
        } else {
            PackRole::Merged
        },
        kit: false,
        source: PackSource {
            provider: "test".into(),
            project: Some(id.into()),
            display_name: id.into(),
        },
        revision: PackRevision {
            version_id: None,
            version_number: None,
            archive_sha256: None,
        },
        pins: PackPins {
            minecraft: None,
            loader: None,
            loader_version: None,
        },
        adapted_to: None,
        installed_at: String::new(),
        baseline: entries
            .iter()
            .map(|entry| {
                let mut row = file(&entry_path(entry), &entry.sha256);
                row.project.clone_from(&entry.registry_id);
                row
            })
            .chain(files)
            .collect(),
    }
}

#[derive(Default)]
pub(super) struct Fixture {
    pub(super) state: PackState,
    pub(super) entries: Vec<InstalledMod>,
    pub(super) inventory: BTreeMap<String, String>,
    pub(super) member_entries: BTreeMap<String, Vec<InstalledMod>>,
    pub(super) metadata: BTreeMap<String, JarDeps>,
}

impl Fixture {
    pub(super) fn install(&mut self, mut entry: InstalledMod, managed: bool) {
        entry.pack_managed = managed;
        self.inventory
            .insert(entry_path(&entry), entry.sha256.clone());
        self.entries.push(entry);
    }

    pub(super) fn add_member(&mut self, member: PackMember, entries: Vec<InstalledMod>) {
        self.member_entries
            .insert(member.member_id.clone(), entries);
        self.state.members.push(member);
    }

    pub(super) fn plan(&self, change: Change, choices: &ReviewChoices) -> Plan {
        plan_pack_change(
            CurrentState {
                entries: &self.entries,
                inventory: &self.inventory,
                pack_state: &self.state,
                member_entries: &self.member_entries,
                jar_metadata: &self.metadata,
                aliases: &AliasMap::from_pairs(&[]),
                runtime: &PackPins {
                    minecraft: Some("1.21.1".into()),
                    loader: Some("fabric".into()),
                    loader_version: Some("0.16.0".into()),
                },
                manifest_sha256: "manifest",
                pack_state_file_sha256: Some("packs"),
            },
            change,
            choices,
        )
        .unwrap()
    }

    #[allow(dead_code)]
    pub(super) fn apply_preview(&mut self, plan: Plan) {
        self.state = plan.pack_state;
        self.entries = plan.entries;
        self.inventory = plan
            .files
            .into_iter()
            .map(|(path, file)| (path, file.sha256))
            .collect();
        self.inventory.extend(
            plan.displace
                .into_keys()
                .map(|hash| (displaced_path(&hash), hash)),
        );
    }
}

pub(super) fn remove(id: &str) -> Change {
    Change::Remove(id.into())
}

pub(super) fn update(member: PackMember, entries: Vec<InstalledMod>) -> Change {
    Change::Update { member, entries }
}

pub(super) const CONFIG: &str = "config/example.toml";

#[test]
fn shared_mod_stays_until_last_member_in_either_order() {
    for (first, last) in [("a", "b"), ("b", "a")] {
        let mut fixture = Fixture::default();
        let shared = entry("shared", "1");
        for id in ["a", "b"] {
            fixture.add_member(
                member(id, std::slice::from_ref(&shared), vec![]),
                vec![shared.clone()],
            );
        }
        fixture.install(shared, true);
        let plan = fixture.plan(remove(first), &ReviewChoices::default());
        assert_eq!(plan.entries.len(), 1);
        assert!(plan.entries[0].pack_managed);
        assert!(plan.decisions.is_empty());
        fixture.apply_preview(plan);
        assert!(fixture
            .plan(remove(last), &ReviewChoices::default())
            .entries
            .is_empty());
    }
}

#[test]
fn removing_deployed_version_offers_surviving_version_defaulting_to_installed() {
    let mut fixture = Fixture::default();
    for (id, version) in [("a", "1"), ("b", "2")] {
        let shared = entry("shared", version);
        fixture.add_member(
            member(id, std::slice::from_ref(&shared), vec![]),
            vec![shared.clone()],
        );
    }
    fixture.install(entry("shared", "1"), true);
    let plan = fixture.plan(remove("a"), &ReviewChoices::default());
    let Decision::Version {
        identity,
        default,
        options,
        ..
    } = &plan.decisions[0]
    else {
        panic!("expected a version choice")
    };
    assert_eq!(default.as_deref(), Some("shared-1"));
    assert!(options
        .iter()
        .any(|option| option.as_deref() == Some("shared-2")));
    let mut choices = ReviewChoices::default();
    choices
        .versions
        .insert(identity.clone(), Some("shared-2".into()));
    assert_eq!(
        fixture.plan(remove("a"), &choices).entries[0].sha256,
        "shared-2"
    );
    let remove_other = fixture.plan(remove("b"), &ReviewChoices::default());
    assert_eq!(remove_other.entries[0].sha256, "shared-1");
    assert!(remove_other.decisions.is_empty());
}

#[test]
fn claiming_then_releasing_a_player_mod_does_not_make_it_removable() {
    let mut fixture = Fixture::default();
    let shared = entry("shared", "1");
    fixture.install(shared.clone(), false);
    let plan = fixture.plan(
        Change::Add {
            member: member("a", std::slice::from_ref(&shared), vec![]),
            entries: vec![shared],
        },
        &ReviewChoices::default(),
    );
    assert!(plan.entries[0].pack_managed);
    fixture.apply_preview(plan);
    let plan = fixture.plan(remove("a"), &ReviewChoices::default());
    assert_eq!(plan.entries.len(), 1);
    assert!(!plan.entries[0].pack_managed);
}

#[test]
fn changed_deleted_mod_offers_restore_and_disabled_mod_stays_disabled_on_rename() {
    for deleted in [true, false] {
        let mut fixture = Fixture::default();
        let mut old = entry("shared", "1");
        fixture.add_member(
            member("a", std::slice::from_ref(&old), vec![]),
            vec![old.clone()],
        );
        old.enabled = false;
        if !deleted {
            fixture.install(old, true);
        }
        let new = entry("shared", "2");
        let change = update(member("a", std::slice::from_ref(&new), vec![]), vec![new]);
        let plan = fixture.plan(change.clone(), &ReviewChoices::default());
        if deleted {
            assert!(plan.entries.is_empty());
            let Decision::Version {
                identity,
                reason: VersionReason::RemovedVsModified,
                default: None,
                ..
            } = &plan.decisions[0]
            else {
                panic!("expected a restore choice")
            };
            let mut choices = ReviewChoices::default();
            choices
                .versions
                .insert(identity.clone(), Some("shared-2".into()));
            assert!(fixture
                .plan(change, &choices)
                .files
                .contains_key("mods/shared-2.jar"));
        } else {
            assert!(!plan.entries[0].enabled);
            assert!(plan.files.contains_key("mods/shared-2.jar.disabled"));
            assert!(plan.decisions.is_empty());
        }
    }
}

#[test]
fn duplicate_and_different_files_restore_in_either_removal_order() {
    for b_hash in ["a", "b"] {
        for (first, last) in [("a", "b"), ("b", "a")] {
            let mut fixture = Fixture::default();
            fixture.add_member(member("a", &[], vec![file(CONFIG, "a")]), vec![]);
            fixture.inventory.insert(CONFIG.into(), "a".into());
            let mut take_b = ReviewChoices::default();
            take_b.files.insert(CONFIG.into(), Some("b".into()));
            let plan = fixture.plan(
                Change::Add {
                    member: member("b", &[], vec![file(CONFIG, b_hash)]),
                    entries: vec![],
                },
                &take_b,
            );
            fixture.apply_preview(plan);
            let plan = fixture.plan(remove(first), &ReviewChoices::default());
            assert_eq!(
                plan.files[CONFIG].sha256,
                if last == "a" { "a" } else { b_hash }
            );
            fixture.apply_preview(plan);
            assert!(!fixture
                .plan(remove(last), &ReviewChoices::default())
                .files
                .contains_key(CONFIG));
        }
    }
}

#[test]
fn overwritten_player_file_returns_from_displaced_storage() {
    let mut fixture = Fixture::default();
    fixture.inventory.insert(CONFIG.into(), "player".into());
    let change = Change::Add {
        member: member("a", &[], vec![file(CONFIG, "member")]),
        entries: vec![],
    };
    let plan = fixture.plan(change.clone(), &ReviewChoices::default());
    assert_eq!(plan.files[CONFIG].sha256, "player");
    assert!(
        matches!(&plan.decisions[0], Decision::File { default: Some(hash), .. } if hash == "player")
    );
    let mut choices = ReviewChoices::default();
    choices.files.insert(CONFIG.into(), Some("member".into()));
    let plan = fixture.plan(change, &choices);
    assert_eq!(plan.displace["player"], FileSource::Live(CONFIG.into()));
    fixture.apply_preview(plan);
    let plan = fixture.plan(remove("a"), &ReviewChoices::default());
    assert_eq!(
        plan.files[CONFIG].source,
        FileSource::Displaced(displaced_path("player"))
    );
    assert_eq!(
        plan.fingerprint.paths[&displaced_path("player")].as_deref(),
        Some("player")
    );
}

#[test]
fn player_edit_is_kept_on_update_and_remove_with_restore_offered() {
    let mut fixture = Fixture::default();
    fixture.add_member(member("a", &[], vec![file(CONFIG, "old")]), vec![]);
    fixture.inventory.insert(CONFIG.into(), "edit".into());
    let plan = fixture.plan(
        update(member("a", &[], vec![file(CONFIG, "new")]), vec![]),
        &ReviewChoices::default(),
    );
    assert_eq!(plan.files[CONFIG].sha256, "edit");
    assert!(
        matches!(&plan.decisions[0], Decision::File { options, .. } if options.contains(&Some("new".into())))
    );
    let player = FileLayer {
        source: LayerSource::Player,
        sha256: "original".into(),
    };
    let deployed = FileLayer {
        source: LayerSource::Member("a".into()),
        sha256: "old".into(),
    };
    fixture
        .state
        .layers
        .insert(CONFIG.into(), vec![player, deployed]);
    fixture
        .inventory
        .insert(displaced_path("original"), "original".into());
    let plan = fixture.plan(remove("a"), &ReviewChoices::default());
    assert_eq!(plan.files[CONFIG].sha256, "edit");
    assert!(
        matches!(&plan.decisions[0], Decision::File { options, .. } if options.contains(&Some("original".into())))
    );
}

#[test]
fn removed_library_is_retained_for_a_required_dependency() {
    let mut fixture = Fixture::default();
    let library = entry("library", "1");
    fixture.add_member(
        member("a", std::slice::from_ref(&library), vec![]),
        vec![library.clone()],
    );
    fixture.install(library, true);
    let mut player = entry("player", "1");
    player.depends_on = vec!["library".into()];
    fixture.install(player, false);
    let plan = fixture.plan(remove("a"), &ReviewChoices::default());
    let retained = plan
        .entries
        .iter()
        .find(|entry| entry.sha256 == "library-1")
        .unwrap();
    assert!(!retained.pack_managed);
    assert!(plan.issues.iter().any(|issue| matches!(issue, Issue::RetainedDependency { required_by, .. } if required_by == "mods/player-1.jar")));
}

#[test]
fn approving_a_shared_library_update_can_break_another_members_pin() {
    let mut fixture = Fixture::default();
    let old = entry("library", "1");
    for id in ["a", "b"] {
        let mut pack = member(id, std::slice::from_ref(&old), vec![]);
        pack.baseline[0].version_id = Some("1".into());
        fixture.add_member(pack, vec![old.clone()]);
    }
    fixture.install(old, true);
    let new = entry("library", "2");
    let change = update(
        member("a", std::slice::from_ref(&new), vec![]),
        vec![new.clone()],
    );
    let mut choices = ReviewChoices::default();
    choices
        .versions
        .insert(content_identity(&new), Some(new.sha256.clone()));
    let plan = fixture.plan(change.clone(), &choices);
    assert!(plan.broken);
    assert!(!plan.applicable);
    assert!(plan
        .issues
        .iter()
        .any(|issue| matches!(issue, Issue::PackPinNotMet { member_id, .. } if member_id == "b")));
    choices.apply_anyway = true;
    assert!(fixture.plan(change, &choices).applicable);
}

#[test]
fn matching_primary_ids_block_until_answered_but_nested_ids_are_informational() {
    let mut fixture = Fixture::default();
    let mut first = entry("first", "1");
    first.mod_jar_id = Some("shared".into());
    first.provided_mod_ids = vec!["mixinextras".into()];
    fixture.install(first.clone(), false);
    let mut second = entry("second", "2");
    second.mod_jar_id = Some("shared".into());
    second.provided_mod_ids = vec!["mixinextras".into()];
    let change = Change::Add {
        member: member("a", std::slice::from_ref(&second), vec![]),
        entries: vec![second.clone()],
    };
    let mut choices = ReviewChoices {
        apply_anyway: true,
        ..ReviewChoices::default()
    };
    let plan = fixture.plan(change.clone(), &choices);
    assert!(!plan.applicable);
    assert!(plan.decisions.iter().any(|decision| matches!(decision, Decision::SameMod { primary_id, .. } if primary_id == "shared")));
    choices.same_mod.push(SameModAnswer {
        first: content_identity(&first),
        second: content_identity(&second),
        same: false,
    });
    let plan = fixture.plan(change.clone(), &choices);
    assert!(plan.applicable);
    assert_eq!(plan.pack_state.same_mod.len(), 1);
    assert!(plan.issues.iter().any(
        |issue| matches!(issue, Issue::ProvidedIdCollision { id, .. } if id == "mixinextras")
    ));
    choices.same_mod[0].same = true;
    assert_eq!(fixture.plan(change, &choices).entries.len(), 1);
}

#[test]
fn detach_gives_deployed_content_and_files_to_the_player() {
    let mut fixture = Fixture::default();
    let shared = entry("shared", "1");
    fixture.add_member(
        member(
            "base",
            std::slice::from_ref(&shared),
            vec![file(CONFIG, "config")],
        ),
        vec![shared.clone()],
    );
    fixture.install(shared, true);
    fixture.inventory.insert(CONFIG.into(), "config".into());
    let plan = fixture.plan(Change::Detach("base".into()), &ReviewChoices::default());
    assert!(plan.pack_state.members.is_empty());
    assert_eq!(plan.pack_state.user_wanted.len(), 1);
    assert!(!plan.entries[0].pack_managed);
    assert_eq!(plan.files[CONFIG].sha256, "config");
    assert!(plan.decisions.is_empty());
}

#[test]
fn legacy_base_file_previews_match_three_way_defaults_and_conflicts() {
    use crate::pack_merge::PlanActionKind;

    for (base, ours, theirs) in [
        (Some("a"), Some("a"), Some("a")),
        (Some("a"), Some("a"), Some("b")),
        (Some("a"), Some("a"), None),
        (Some("a"), Some("edit"), Some("a")),
        (Some("a"), Some("edit"), Some("b")),
        (Some("a"), Some("b"), Some("b")),
        (Some("a"), Some("edit"), None),
        (Some("a"), None, Some("b")),
        (Some("a"), None, Some("a")),
        (Some("a"), None, None),
        (None, Some("player"), None),
        (None, Some("player"), Some("player")),
        (None, Some("player"), Some("b")),
        (None, None, Some("b")),
    ] {
        let baseline =
            |hash: Option<&str>| hash.into_iter().map(|hash| file(CONFIG, hash)).collect();
        let mut fixture = Fixture::default();
        fixture.add_member(member("base", &[], baseline(base)), vec![]);
        if let Some(hash) = ours {
            fixture.inventory.insert(CONFIG.into(), hash.into());
        }
        let change = update(member("base", &[], baseline(theirs)), vec![]);
        let legacy = three_way(CONFIG, base, theirs, ours.map(|hash| (CONFIG, hash)));
        let plan = fixture.plan(change, &ReviewChoices::default());
        let action = legacy.actions.first().map(|action| &action.kind);
        let expected = match action {
            Some(PlanActionKind::Add | PlanActionKind::Update) => theirs,
            Some(PlanActionKind::Remove) => None,
            _ => ours,
        };
        let expected_reason = legacy.conflicts.first().map(|conflict| &conflict.kind);
        let reason = plan.decisions.first().map(|decision| match decision {
            Decision::File { reason, .. } => reason,
            other => panic!("unexpected {other:?}"),
        });
        assert_eq!(
            plan.files.get(CONFIG).map(|file| file.sha256.as_str()),
            expected,
            "{base:?} {ours:?} {theirs:?}"
        );
        assert_eq!(reason, expected_reason, "{base:?} {ours:?} {theirs:?}");
    }
}

#[test]
fn legacy_base_upgrade_of_disabled_or_deleted_jar_reuses_merge_behavior() {
    let path = "mods/legacy.jar";
    let disabled = "mods/legacy.jar.disabled";
    for ours in [None, Some((disabled, "old")), Some((path, "old"))] {
        let mut fixture = Fixture::default();
        fixture.add_member(member("base", &[], vec![file(path, "old")]), vec![]);
        if let Some((path, hash)) = ours {
            fixture.inventory.insert(path.into(), hash.into());
        }
        let change = update(member("base", &[], vec![file(path, "new")]), vec![]);
        let legacy = three_way(path, Some("old"), Some("new"), ours);
        let plan = fixture.plan(change, &ReviewChoices::default());
        if let Some(action) = legacy.actions.first() {
            assert_eq!(plan.files[&action.target_path].sha256, "new");
            assert_eq!(plan.entries[0].enabled, action.enabled);
            assert!(plan.entries[0].pack_managed);
        } else {
            assert_eq!(legacy.conflicts[0].kind, ConflictKind::RemovedVsModified);
            assert!(matches!(
                &plan.decisions[0],
                Decision::Version {
                    reason: VersionReason::RemovedVsModified,
                    default: None,
                    ..
                }
            ));
            assert!(plan.entries.is_empty());
        }
    }
}

#[test]
fn fingerprints_absent_destinations_and_contents_used_for_dependency_resolution() {
    let mut fixture = Fixture::default();
    fixture.install(entry("player", "1"), false);
    let latest = entry("pack", "1");
    let plan = fixture.plan(
        Change::Add {
            member: member("a", std::slice::from_ref(&latest), vec![]),
            entries: vec![latest],
        },
        &ReviewChoices::default(),
    );
    assert_eq!(plan.fingerprint.manifest_sha256, "manifest");
    assert_eq!(
        plan.fingerprint.pack_state_file_sha256.as_deref(),
        Some("packs")
    );
    assert_eq!(
        plan.fingerprint.pack_state_sha256,
        Fingerprint::hash_pack_state(&fixture.state).unwrap()
    );
    assert_eq!(
        plan.fingerprint.paths["mods/player-1.jar"].as_deref(),
        Some("player-1")
    );
    assert_eq!(plan.fingerprint.paths["mods/pack-1.jar"], None);
    assert_eq!(plan.fingerprint.paths["mods/pack-1.jar.disabled"], None);
}

#[test]
fn checks_dependency_versions_across_incoming_and_existing_content() {
    use crate::health::dependency_ops::{
        DependencyDecl, DependencyImportance, DependencySource, VersionGrammar,
    };

    let mut fixture = Fixture::default();
    let mut player = entry("player", "1");
    player.depends_on = vec!["library".into()];
    fixture.metadata.insert(
        player.sha256.clone(),
        JarDeps {
            dependency_decls: vec![DependencyDecl {
                declaring_mod_id: Some("player".into()),
                target_id: "library".into(),
                version_ranges: vec![">=2.0".into()],
                importance: DependencyImportance::Required,
                grammar: VersionGrammar::Fabric,
                source: DependencySource::FabricDepends,
            }],
            ..JarDeps::default()
        },
    );
    fixture.install(player, false);
    for (version, broken) in [("1.0", true), ("2.0", false)] {
        let library = entry("library", version);
        let change = Change::Add {
            member: member("a", std::slice::from_ref(&library), vec![]),
            entries: vec![library],
        };
        let plan = fixture.plan(change, &ReviewChoices::default());
        assert_eq!(plan.broken, broken);
        assert_eq!(plan.applicable, !broken);
        assert_eq!(
            plan.issues
                .iter()
                .any(|issue| matches!(issue, Issue::RequiredDependency {
            path, dependency, wrong_version: true,
        } if path == "mods/player-1.jar" && dependency == "library")),
            broken
        );
    }
}

/// A break whose range holds means the loader will refuse to start the game, so
/// it blocks the review the same way a broken dependency does (owner decision
/// 2026-12-04), on every layer.
#[test]
fn a_declared_incompatibility_that_holds_blocks_until_apply_anyway() {
    use crate::health::dependency_ops::{IncompatibilityDecl, IncompatibilitySource};

    let mut fixture = Fixture::default();
    let mut sodium = entry("sodium", "0.6.0-beta.1");
    sodium.sha256 = "sodium-jar".into();
    fixture.metadata.insert(
        sodium.sha256.clone(),
        JarDeps {
            mod_jar_id: Some("sodium".into()),
            incompatible_deps: vec!["iris".into()],
            incompatibility_decls: vec![IncompatibilityDecl {
                declaring_mod_id: Some("sodium".into()),
                mod_id: "iris".into(),
                version_ranges: vec!["<=1.7.3".into()],
                source: IncompatibilitySource::FabricBreaks,
            }],
            ..JarDeps::default()
        },
    );
    let mut iris = entry("iris", "1.7.0");
    iris.sha256 = "iris-jar".into();
    fixture.metadata.insert(
        iris.sha256.clone(),
        JarDeps {
            mod_jar_id: Some("iris".into()),
            ..JarDeps::default()
        },
    );
    let entries = vec![sodium, iris];
    let change = Change::Add {
        member: member("pack", &entries, vec![]),
        entries,
    };

    let plan = fixture.plan(change.clone(), &ReviewChoices::default());
    assert!(plan
        .issues
        .iter()
        .any(|issue| matches!(issue, Issue::DeclaredIncompatibility { .. })));
    assert!(plan.broken, "a break that holds stops the game starting");
    assert!(!plan.applicable);
    let Decision::ApplyAnyway { selected: false } = plan
        .decisions
        .iter()
        .find(|decision| matches!(decision, Decision::ApplyAnyway { .. }))
        .expect("the review needs an explicit apply anyway")
    else {
        panic!("apply anyway must default to declining");
    };

    let choices = ReviewChoices {
        apply_anyway: true,
        ..ReviewChoices::default()
    };
    assert!(fixture.plan(change, &choices).applicable);
}

/// A declaration only applies inside its version range; the pack the owner
/// merged on 2026-12-04 is outside every one Sodium declares.
#[test]
fn declared_incompatibilities_are_evaluated_against_the_installed_version() {
    use crate::health::dependency_ops::{IncompatibilityDecl, IncompatibilitySource};

    let decl = |id: &str, range: &str| IncompatibilityDecl {
        declaring_mod_id: Some("sodium".into()),
        mod_id: id.into(),
        version_ranges: vec![range.into()],
        source: IncompatibilitySource::FabricBreaks,
    };
    // Sodium 0.6.0-beta.1's real `breaks` block against the versions the pack
    // the owner merged on 2026-12-04 ships; none of those ranges holds.
    let add = |decls: Vec<IncompatibilityDecl>, flat: Vec<&str>, iris: &str| {
        let mut fixture = Fixture::default();
        let mut entries = Vec::new();
        for (id, version) in [
            ("sodium", "0.6.0-beta.1"),
            ("iris", iris),
            ("reeses-sodium-options", "1.8.0+mc1.21.1"),
        ] {
            let mut target = entry(id, version);
            target.sha256 = format!("{id}-jar");
            entries.push(target);
        }
        let sodium = &mut entries[0];
        sodium.incompatible_deps = flat.iter().map(|id| (*id).into()).collect();
        fixture.metadata.insert(
            sodium.sha256.clone(),
            JarDeps {
                mod_jar_id: Some("sodium".into()),
                incompatible_deps: flat.iter().map(|id| (*id).into()).collect(),
                incompatibility_decls: decls,
                ..JarDeps::default()
            },
        );
        for target in &entries[1..] {
            fixture.metadata.insert(
                target.sha256.clone(),
                JarDeps {
                    mod_jar_id: target.mod_jar_id.clone(),
                    ..JarDeps::default()
                },
            );
        }
        let change = Change::Add {
            member: member("pack", &entries, vec![]),
            entries,
        };
        fixture.plan(change, &ReviewChoices::default())
    };
    let broken = |plan: &Plan| {
        plan.issues
            .iter()
            .filter_map(|issue| match issue {
                Issue::DeclaredIncompatibility { incompatible, .. } => Some(incompatible.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let unverifiable = |plan: &Plan| {
        plan.issues
            .iter()
            .filter_map(|issue| match issue {
                Issue::UnverifiableIncompatibility { incompatible, .. } => {
                    Some(incompatible.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let unknown = |plan: &Plan| {
        plan.issues
            .iter()
            .filter_map(|issue| match issue {
                Issue::CannotVerify {
                    dependency: Some(dependency),
                    ..
                } => Some(dependency.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    let real = vec![
        decl("iris", "<=1.7.3"),
        decl("reeses-sodium-options", "<=1.7.3"),
        decl("sodium-extra", "<=0.5.7"),
    ];
    for (iris, expected) in [
        ("1.8.0-beta.3+mc1.21.1", Vec::<String>::new()),
        ("1.7.3", vec!["iris".to_string()]),
    ] {
        let plan = add(real.clone(), vec!["iris"], iris);
        assert_eq!(broken(&plan), expected, "iris {iris}");
        assert!(
            unknown(&plan).is_empty(),
            "iris {iris}: {:?}",
            unknown(&plan)
        );
    }

    // A declaration Agora cannot interpret says so in its own words: a warning
    // about a break, not a missing dependency, and never broken.
    let plan = add(vec![decl("iris", ">1.x")], vec![], "1.8.0-beta.3+mc1.21.1");
    assert!(broken(&plan).is_empty(), "{:?}", broken(&plan));
    assert!(!plan.broken && plan.applicable);
    assert!(unknown(&plan).is_empty(), "{:?}", unknown(&plan));
    assert_eq!(
        unverifiable(&plan),
        ["iris".to_string()],
        "{:?}",
        plan.issues
    );

    // An older parse carries only the flat list: no ranges to evaluate, so it is
    // health's soft warning, not a review blocker.
    let plan = add(vec![], vec!["iris"], "1.8.0-beta.3+mc1.21.1");
    assert!(broken(&plan).is_empty(), "{:?}", broken(&plan));
    assert!(unknown(&plan).is_empty(), "{:?}", unknown(&plan));
}

/// Owner decision 2026-12-04: an installed mod the pack ships at another version
/// is a mod decision, whichever way the versions differ and whichever
/// dependency installed it. The default keeps the installed file.
#[test]
fn an_installed_mod_at_another_version_is_a_decision_that_keeps_it() {
    for (installed, shipped) in [("0.116.18", "0.104.0"), ("0.100.0", "0.104.0")] {
        let mut fixture = Fixture::default();
        let mut api = entry("fabric-api", installed);
        api.installed_as_dependency = true;
        fixture.install(api.clone(), false);
        let packed = entry("fabric-api", shipped);
        let change = Change::Add {
            member: member("a", std::slice::from_ref(&packed), vec![]),
            entries: vec![packed.clone()],
        };

        let plan = fixture.plan(change.clone(), &ReviewChoices::default());
        let Decision::Version {
            identity,
            reason: VersionReason::DifferentVersions,
            default,
            options,
            ..
        } = &plan.decisions[0]
        else {
            panic!("expected a version decision, got {:?}", plan.decisions);
        };
        assert_eq!(default.as_deref(), Some(api.sha256.as_str()));
        assert!(options.contains(&Some(packed.sha256.clone())));
        assert!(plan.applicable);
        assert!(plan
            .issues
            .iter()
            .any(|issue| matches!(issue, Issue::VersionDifference { .. })));
        // Applying the review as it stands leaves the installed file in place.
        assert_eq!(plan.entries[0].sha256, api.sha256);
        assert!(plan.files.contains_key(&entry_path(&api)));
        assert!(!plan.files.contains_key(&entry_path(&packed)));

        // Choosing the pack's version replaces it, and keeps the file it
        // displaces so removing the pack can put it back.
        let mut choices = ReviewChoices::default();
        choices
            .versions
            .insert(identity.clone(), Some(packed.sha256.clone()));
        let plan = fixture.plan(change, &choices);
        assert_eq!(plan.entries[0].sha256, packed.sha256);
        assert!(plan.files.contains_key(&entry_path(&packed)));
        assert!(!plan.files.contains_key(&entry_path(&api)));
        assert!(plan
            .pack_state
            .displaced_player_versions
            .values()
            .flatten()
            .any(|entry| entry.sha256 == api.sha256));
    }
}

#[test]
fn declining_a_member_file_preserves_its_bytes_for_local_restore() {
    let mut fixture = Fixture::default();
    fixture.add_member(member("a", &[], vec![file(CONFIG, "a")]), vec![]);
    fixture.inventory.insert(CONFIG.into(), "a".into());
    let plan = fixture.plan(
        Change::Add {
            member: member("b", &[], vec![file(CONFIG, "b")]),
            entries: vec![],
        },
        &ReviewChoices::default(),
    );
    assert_eq!(plan.files[CONFIG].sha256, "a");
    assert_eq!(
        plan.displace["b"],
        FileSource::Member {
            member_id: "b".into(),
            path: CONFIG.into()
        }
    );
    fixture.apply_preview(plan);
    let plan = fixture.plan(remove("a"), &ReviewChoices::default());
    assert_eq!(
        plan.files[CONFIG].source,
        FileSource::Displaced(displaced_path("b"))
    );
}

#[test]
fn provider_projects_with_the_same_id_are_distinct() {
    let mut fixture = Fixture::default();
    let mut first = entry("first", "1");
    first.provider = Some(ProviderOrigin {
        provider_id: "alpha".into(),
        project_id: "same-id".into(),
        version_id: "1".into(),
    });
    fixture.install(first, false);
    let mut second = entry("second", "1");
    second.provider = Some(ProviderOrigin {
        provider_id: "beta".into(),
        project_id: "same-id".into(),
        version_id: "1".into(),
    });
    let plan = fixture.plan(
        Change::Add {
            member: member("a", std::slice::from_ref(&second), vec![]),
            entries: vec![second],
        },
        &ReviewChoices::default(),
    );
    assert!(plan.decisions.is_empty());
    assert_eq!(plan.entries.len(), 2);
    assert!(!plan.entries[0].pack_managed);
    assert!(plan.entries[1].pack_managed);
}

#[test]
fn a_player_override_with_a_new_filename_keeps_member_ownership() {
    let mut fixture = Fixture::default();
    let shipped = entry("shared", "pack");
    fixture.add_member(
        member("base", std::slice::from_ref(&shipped), vec![]),
        vec![shipped],
    );
    let mut installed = entry("shared", "player");
    installed.filename = "renamed.jar".into();
    fixture.state.overrides.insert(
        content_identity(&installed).record_key(),
        PlayerOverride {
            version_id: "sha256:shared-player".into(),
            declined_members: BTreeSet::from(["base".into()]),
        },
    );
    fixture.install(installed, true);
    let next = entry("shared", "next");
    let plan = fixture.plan(
        update(
            member("base", std::slice::from_ref(&next), vec![]),
            vec![next],
        ),
        &ReviewChoices::default(),
    );
    assert_eq!(plan.entries[0].filename, "renamed.jar");
    assert!(plan.entries[0].pack_managed);
    assert!(
        matches!(&plan.decisions[0], Decision::Version { default: Some(hash), .. }
        if hash == "shared-player")
    );
}
