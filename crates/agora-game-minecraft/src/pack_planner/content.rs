use super::*;

#[derive(Clone)]
struct Want {
    member_id: String,
    path: String,
    identity: ContentIdentity,
    entry: InstalledMod,
    pin: Option<String>,
}

#[derive(Clone)]
pub(super) struct Present {
    pub(super) path: String,
    pub(super) entry: InstalledMod,
    identity: ContentIdentity,
    untracked: bool,
}

#[derive(Default)]
struct Group {
    old: Vec<Want>,
    wanted: Vec<Want>,
    live: Vec<Present>,
}

struct Selected {
    entry: InstalledMod,
    source: FileSource,
}

#[derive(Default)]
struct Identities(BTreeMap<ContentIdentity, ContentIdentity>);

impl Identities {
    fn root<'a>(&'a self, mut id: &'a ContentIdentity) -> &'a ContentIdentity {
        while let Some(parent) = self.0.get(id) {
            id = parent;
        }
        id
    }

    fn join(&mut self, a: &ContentIdentity, b: &ContentIdentity) {
        let a = self.root(a);
        let b = self.root(b);
        if a != b {
            let rank = |id: &ContentIdentity| matches!(id, ContentIdentity::Sha256(_));
            let (root, child) = if (rank(a), a) < (rank(b), b) {
                (a, b)
            } else {
                (b, a)
            };
            self.0.insert(child.clone(), root.clone());
        }
    }
}

impl Planner<'_> {
    pub(super) fn plan_content(&mut self, transition: &Transition<'_>) -> Result<(), String> {
        let current = &self.current;
        let projects: BTreeMap<_, BTreeSet<_>> = current
            .entries
            .iter()
            .chain(current.member_entries.values().flatten())
            .chain(
                self.plan
                    .pack_state
                    .members
                    .iter()
                    .filter_map(|member| transition.artifacts(&member.member_id))
                    .flatten(),
            )
            .map(content_identity)
            .fold(BTreeMap::new(), |mut projects, identity| {
                if let ContentIdentity::Project(project)
                | ContentIdentity::ProviderProject { project, .. } = &identity
                {
                    projects
                        .entry(project.clone())
                        .or_insert_with(BTreeSet::new)
                        .insert(identity);
                }
                projects
            });
        let old: Vec<_> = current
            .pack_state
            .members
            .iter()
            .flat_map(|member| {
                wants(
                    member,
                    current
                        .member_entries
                        .get(&member.member_id)
                        .map_or(&[], Vec::as_slice),
                    current.entries,
                    &projects,
                )
            })
            .collect();
        let wanted: Vec<_> = self
            .plan
            .pack_state
            .members
            .iter()
            .flat_map(|member| {
                let artifacts = transition.artifacts(&member.member_id).or_else(|| {
                    current
                        .member_entries
                        .get(&member.member_id)
                        .map(Vec::as_slice)
                });
                wants(
                    member,
                    artifacts.unwrap_or_default(),
                    current.entries,
                    &projects,
                )
            })
            .collect();
        let mut live = self.live_content(&old, &wanted);
        let mut identities = self.review_lookalikes(&old, &wanted, &live, transition);
        let mut known_by_hash = BTreeMap::<String, BTreeSet<ContentIdentity>>::new();
        for (id, entry) in old
            .iter()
            .chain(&wanted)
            .map(|want| (&want.identity, &want.entry))
            .chain(live.iter().map(|live| (&live.identity, &live.entry)))
        {
            if !is_hash(id) {
                known_by_hash
                    .entry(entry.sha256.to_ascii_lowercase())
                    .or_default()
                    .insert(id.clone());
            }
        }
        for (hash, ids) in known_by_hash {
            if ids.len() == 1 {
                identities.join(
                    &ContentIdentity::Sha256(hash),
                    ids.first().expect("one identity"),
                );
            }
        }
        // The lazy baseline can contain just paths and hashes. Bridge a three-way
        // path comparison for that baseline when a provider identity is unavailable.
        if transition.updates_member("base") && transition.incoming.is_some() {
            for previous in &old {
                if previous.member_id != "base" {
                    continue;
                }
                for incoming in &wanted {
                    if incoming.member_id == "base"
                        && self.logical_spelling(&incoming.path)
                            == self.logical_spelling(&previous.path)
                        && (is_hash(&previous.identity) || is_hash(&incoming.identity))
                    {
                        identities.join(&previous.identity, &incoming.identity);
                    }
                }
            }
        }
        let mut groups: BTreeMap<_, Group> = BTreeMap::new();
        for want in old {
            groups
                .entry(identities.root(&want.identity).clone())
                .or_default()
                .old
                .push(want);
        }
        for want in wanted {
            groups
                .entry(identities.root(&want.identity).clone())
                .or_default()
                .wanted
                .push(want);
        }
        for entry in &mut live {
            entry.identity = identities.root(&entry.identity).clone();
            groups
                .entry(entry.identity.clone())
                .or_default()
                .live
                .push(entry.clone());
        }
        let untracked: BTreeSet<_> = live
            .iter()
            .filter(|entry| entry.untracked)
            .map(|entry| entry.path.as_str())
            .collect();
        for path in live
            .iter()
            .filter(|entry| !entry.untracked)
            .map(|entry| &entry.path)
        {
            self.plan.files.remove(path);
        }
        self.plan
            .entries
            .retain(|entry| !is_content_path(&entry_path(entry)));
        let mut selected = Vec::new();
        let mut removable = Vec::new();
        for (identity, group) in &mut groups {
            group.live.retain(|live| {
                let separate_copy = !live.entry.pack_managed
                    && group
                        .old
                        .iter()
                        .any(|old| same_hash(&old.entry.sha256, &live.entry.sha256))
                    && !group.old.iter().chain(&group.wanted).any(|want| {
                        self.logical_spelling(&want.path) == self.logical_spelling(&live.path)
                    });
                if separate_copy {
                    selected.push(Selected {
                        entry: live.entry.clone(),
                        source: FileSource::Live(live.path.clone()),
                    });
                }
                !separate_copy
            });
            if let Some(entry) = self.select_content(identity, group, transition)? {
                selected.push(entry);
            } else if group.wanted.is_empty() {
                removable.extend(group.live.iter().cloned());
            }
            if self.choices.versions.contains_key(identity) {
                for live in group.live.iter().filter(|entry| entry.untracked) {
                    if self.plan.displace.get(&live.entry.sha256)
                        == Some(&FileSource::Live(live.path.clone()))
                    {
                        self.plan.files.remove(&live.path);
                    }
                }
            }
        }
        self.plan.overrides_for_remaining(&groups);
        let mut entries: Vec<_> = selected
            .iter()
            .map(|selected| selected.entry.clone())
            .collect();
        let retained = self.retain_dependencies(&mut entries, removable);
        for (entry, path) in retained {
            selected.push(Selected {
                entry,
                source: FileSource::Live(path),
            });
        }
        let mut by_path = BTreeMap::<String, Vec<Selected>>::new();
        for item in selected {
            by_path
                .entry(self.logical_spelling(&entry_path(&item.entry)))
                .or_default()
                .push(item);
        }
        for path in self
            .current
            .pack_state
            .layers
            .keys()
            .filter(|p| is_content_path(p))
        {
            by_path.entry(path.clone()).or_default();
        }
        let mut untracked_entries = BTreeSet::new();
        for (path, items) in by_path {
            let Some(Selected { mut entry, source }) = self.choose_path(&path, items)? else {
                continue;
            };
            let logical = self.logical_spelling(&entry_path(&entry));
            let path = self.content_path(&logical, entry.enabled);
            entry.filename = logical.rsplit('/').next().unwrap_or_default().into();
            self.observe(&path);
            self.observe(&self.content_path(&logical, !entry.enabled));
            if matches!(&source, FileSource::Live(source) if untracked.contains(source.as_str())) {
                untracked_entries.insert(entry_path(&entry));
            }
            let file = DesiredFile {
                sha256: entry.sha256.clone(),
                source,
            };
            self.plan.files.insert(path, file);
            self.plan.entries.push(entry);
        }
        self.plan.entries.sort_by_key(entry_path);
        self.check_dependencies(&self.plan.entries.clone());
        // A player-owned JAR that stayed in place need not become a manifest entry.
        self.plan
            .entries
            .retain(|entry| !untracked_entries.contains(&entry_path(entry)));
        Ok(())
    }

    fn choose_path(
        &mut self,
        path: &str,
        mut items: Vec<Selected>,
    ) -> Result<Option<Selected>, String> {
        let player_entries = self
            .plan
            .pack_state
            .displaced_player_entries
            .remove(path)
            .unwrap_or_default();
        if let Some(prior) = self.current.pack_state.layers.get(path) {
            for layer in prior {
                let entry = player_entries
                    .iter()
                    .find(|entry| same_hash(&entry.sha256, &layer.sha256));
                if layer.source != LayerSource::Player
                    || items.iter().any(|item| {
                        same_hash(&item.entry.sha256, &layer.sha256)
                            && entry.is_none_or(|recorded| {
                                content_identity(recorded) == content_identity(&item.entry)
                            })
                    })
                {
                    continue;
                }
                if self.check_displaced_object(path, &layer.sha256, items.is_empty()) {
                    items.push(Selected {
                        entry: entry
                            .cloned()
                            .unwrap_or_else(|| bare_entry(path, &layer.sha256)),
                        source: FileSource::Displaced(displaced_path(&layer.sha256)),
                    });
                }
            }
        }
        self.plan.pack_state.layers.remove(path);
        if items.len() < 2 {
            return Ok(items.pop());
        }
        let version = |item: &Selected| PathVersion {
            identity: content_identity(&item.entry),
            sha256: item.entry.sha256.clone(),
        };
        let mut options: Vec<_> = items.iter().map(|item| Some(version(item))).collect();
        options.push(None);
        let mut supplied = items
            .iter()
            .filter(|item| item.entry.pack_managed)
            .map(&version);
        let incoming = supplied
            .next()
            .filter(|first| supplied.all(|candidate| &candidate == first));
        let default = items.iter().find(|item| {
            matches!(&item.source, FileSource::Live(current) if self.logical_spelling(current) == path)
        }).map(version);
        let path_key = fold_path_case(path);
        let selected = if let Some(choice) = self.choices.paths.get(&path_key) {
            choice.clone()
        } else if let Some(choice) = self.choices.files.get(&path_key) {
            choice
                .as_ref()
                .map(|hash| {
                    items
                        .iter()
                        .find(|item| same_hash(&item.entry.sha256, hash))
                        .map(version)
                        .ok_or_else(|| format!("Unavailable path choice for {path}"))
                })
                .transpose()?
        } else {
            default.clone()
        };
        if !options.contains(&selected) {
            return Err(format!("Unavailable path choice for {path}"));
        }
        self.plan.decisions.push(Decision::PathCollision {
            path: path.to_owned(),
            incoming,
            options,
            default,
            selected: selected.clone(),
        });

        let mut layers = Vec::new();
        let mut winner = None;
        for item in items {
            let hash = item.entry.sha256.clone();
            let sources: Vec<_> = self
                .plan
                .pack_state
                .members
                .iter()
                .filter(|member| {
                    member.baseline.iter().any(|file| {
                        self.logical_spelling(&file.path) == path && same_hash(&file.sha256, &hash)
                    })
                })
                .map(|member| LayerSource::Member(member.member_id.clone()))
                .collect();
            if sources.is_empty() || !item.entry.pack_managed {
                layers.push(FileLayer {
                    source: LayerSource::Player,
                    sha256: hash.clone(),
                });
            }
            layers.extend(sources.into_iter().map(|source| FileLayer {
                source,
                sha256: hash.clone(),
            }));
            if winner.is_none() && selected.as_ref() == Some(&version(&item)) {
                winner = Some(item);
            } else {
                if !item.entry.pack_managed {
                    self.plan
                        .pack_state
                        .displaced_player_entries
                        .entry(path.into())
                        .or_default()
                        .push(item.entry);
                }
                self.displace_file(&hash, item.source);
            }
        }
        if let Some(winner) = &winner {
            let hash = &winner.entry.sha256;
            layers.sort_by_key(|layer| same_hash(hash, &layer.sha256));
        }
        self.plan.pack_state.layers.insert(path.into(), layers);
        Ok(winner)
    }

    fn live_content(&mut self, old: &[Want], wanted: &[Want]) -> Vec<Present> {
        let mut tracked = BTreeMap::new();
        for entry in self.current.entries {
            let path = entry_path(entry);
            if !is_content_path(&path) {
                continue;
            }
            let logical = self.logical_spelling(&path);
            tracked.insert(logical, entry.clone());
        }
        let mut candidates = BTreeMap::new();
        for want in old.iter().chain(wanted) {
            let path = self.logical_spelling(&want.path);
            candidates.entry(path).or_insert(want);
        }
        let paths: BTreeSet<_> = tracked
            .keys()
            .chain(candidates.keys())
            .chain(
                self.current
                    .inventory
                    .keys()
                    .filter(|path| is_enabled_jar(path)),
            )
            .cloned()
            .collect();
        let mut present = Vec::new();
        for path in paths {
            let regular = self.observe(&path).map(str::to_owned);
            let disabled_path = self.content_path(&path, false);
            let disabled = self.observe(&disabled_path).map(str::to_owned);
            let (path, hash) = match (regular, disabled) {
                (Some(hash), _) => (path, hash),
                (_, Some(hash)) => (disabled_path, hash),
                _ => continue,
            };
            let logical = logical_path(&path);
            let untracked = !tracked.contains_key(logical) && !candidates.contains_key(logical);
            let (mut entry, identity) = if let Some(entry) = tracked.get(logical) {
                let identity = content_identity(entry);
                if same_hash(&hash, &entry.sha256) {
                    (entry.clone(), identity)
                } else {
                    let mut actual = bare_entry(&path, &hash);
                    set_project_identity(&mut actual, &identity, None);
                    actual.pack_managed = entry.pack_managed;
                    actual.installed_as_dependency = entry.installed_as_dependency;
                    actual.update_pinned = entry.update_pinned;
                    (actual, identity)
                }
            } else if let Some(want) = candidates.get(logical) {
                if same_hash(&hash, &want.entry.sha256) {
                    (want.entry.clone(), want.identity.clone())
                } else if old
                    .iter()
                    .any(|old| self.logical_spelling(&old.path) == logical)
                {
                    let mut actual = bare_entry(&path, &hash);
                    set_project_identity(&mut actual, &want.identity, None);
                    (actual, want.identity.clone())
                } else {
                    // An untracked jar at a future destination is live player content.
                    let entry = bare_entry(&path, &hash);
                    let identity = content_identity(&entry);
                    (entry, identity)
                }
            } else {
                let entry = bare_entry(&path, &hash);
                let identity = content_identity(&entry);
                (entry, identity)
            };
            entry.enabled = !is_disabled(&path);
            entry.sha256.make_ascii_lowercase();
            present.push(Present {
                path,
                entry,
                identity,
                untracked,
            });
        }
        present
    }

    fn review_lookalikes(
        &mut self,
        old: &[Want],
        wanted: &[Want],
        live: &[Present],
        transition: &Transition<'_>,
    ) -> Identities {
        let mut primary = BTreeMap::<String, BTreeSet<ContentIdentity>>::new();
        let mut provided = primary.clone();
        for (id, entry) in wanted
            .iter()
            .map(|want| (&want.identity, &want.entry))
            .chain(
                live.iter()
                    .filter(|live| {
                        transition.detach
                            || !old.iter().any(|old| old.identity == live.identity)
                            || wanted.iter().any(|want| want.identity == live.identity)
                            || self
                                .current
                                .pack_state
                                .user_wanted
                                .contains(&live.identity.record_key())
                    })
                    .map(|live| (&live.identity, &live.entry)),
            )
        {
            let metadata = self.current.jar_metadata.get(&entry.sha256);
            if let Some(jar_id) = metadata
                .and_then(|jar| jar.mod_jar_id.as_ref())
                .or(entry.mod_jar_id.as_ref())
            {
                primary
                    .entry(jar_id.to_ascii_lowercase())
                    .or_default()
                    .insert(id.clone());
            }
            for jar_id in entry.provided_mod_ids.iter().chain(
                metadata
                    .into_iter()
                    .flat_map(|jar| jar.provided_mods.iter().map(|provided| &provided.mod_id)),
            ) {
                provided
                    .entry(jar_id.to_ascii_lowercase())
                    .or_default()
                    .insert(id.clone());
            }
        }
        for (id, owners) in &mut provided {
            owners.extend(primary.get(id).into_iter().flatten().cloned());
        }
        let mut identities = Identities::default();
        for answer in &self.plan.pack_state.same_mod {
            if answer.same {
                identities.join(&answer.first, &answer.second);
            }
        }
        for (primary_id, ids) in primary {
            let ids: Vec<_> = ids.into_iter().collect();
            for (index, first) in ids.iter().enumerate() {
                for second in &ids[index + 1..] {
                    let matches = |answer: &&SameModAnswer| {
                        (&answer.first == first && &answer.second == second)
                            || (&answer.first == second && &answer.second == first)
                    };
                    if let Some(answer) = self.choices.same_mod.iter().find(matches) {
                        identities = Identities::default();
                        self.plan
                            .pack_state
                            .same_mod
                            .retain(|saved| !matches(&saved));
                        self.plan.pack_state.same_mod.push(answer.clone());
                        for answer in &self.plan.pack_state.same_mod {
                            if answer.same {
                                identities.join(&answer.first, &answer.second);
                            }
                        }
                    } else if !self
                        .plan
                        .pack_state
                        .same_mod
                        .iter()
                        .any(|answer| matches(&answer))
                        && identities.root(first) != identities.root(second)
                    {
                        self.plan.decisions.push(Decision::SameMod {
                            primary_id: primary_id.clone(),
                            first: first.clone(),
                            second: second.clone(),
                        });
                    }
                }
            }
        }
        for (id, owners) in provided {
            if owners.len() > 1 {
                self.plan.issues.push(Issue::ProvidedIdCollision {
                    id,
                    identities: owners.into_iter().collect(),
                });
            }
        }
        identities
    }

    fn select_content(
        &mut self,
        identity: &ContentIdentity,
        group: &Group,
        transition: &Transition<'_>,
    ) -> Result<Option<Selected>, String> {
        let key = identity.record_key();
        let previous_override = self.plan.pack_state.overrides.get(&key).cloned();
        let live = group
            .live
            .iter()
            .find(|live| live.untracked)
            .or_else(|| {
                group.live.iter().find(|live| {
                    previous_override
                        .as_ref()
                        .is_some_and(|record| override_matches(record, &live.entry))
                })
            })
            .or_else(|| {
                group.live.iter().find(|live| {
                    !live.entry.pack_managed
                        && !group
                            .old
                            .iter()
                            .any(|old| same_hash(&old.entry.sha256, &live.entry.sha256))
                })
            })
            .or_else(|| group.live.first());
        let wanted = &group.wanted;
        let old_owns = !group.old.is_empty();
        let personal = self.plan.pack_state.user_wanted.contains(&key)
            || group.live.iter().any(|live| {
                self.plan
                    .pack_state
                    .user_wanted
                    .contains(&content_identity(&live.entry).record_key())
            })
            || live.is_some_and(|live| {
                live.untracked
                    || !old_owns && !live.entry.pack_managed && !live.entry.installed_as_dependency
            });
        // An installed file no member ships is the instance's, whoever put it
        // there: a dependency-installed mod is still a mod decision against the
        // pack's version, and its bytes stay restorable (owner decision
        // 2026-12-04). Unlike `personal` this does not claim the project for the
        // player, so a dependency the pack supplied can still go with it.
        let installed_only = !old_owns && live.is_some();
        let matching_old = group
            .old
            .iter()
            .find(|want| transition.updates_member(&want.member_id));
        let legacy_no_baseline = transition.incoming.is_some()
            && transition
                .previous
                .is_some_and(|member| member.role == PackRole::Base && member.baseline.is_empty())
            && live.is_some()
            && group
                .wanted
                .iter()
                .any(|want| transition.updates_member(&want.member_id));
        let detached = transition.detach
            && live.is_some_and(|live| {
                matching_old.is_some_and(|old| {
                    same_hash(&old.entry.sha256, &live.entry.sha256)
                        || !wanted
                            .iter()
                            .any(|want| same_hash(&want.entry.sha256, &live.entry.sha256))
                })
            });
        if detached {
            self.plan.pack_state.temporary_claims.remove(&key);
            self.plan.pack_state.user_wanted.insert(key.clone());
        } else if personal
            && !wanted.is_empty()
            && self.plan.pack_state.user_wanted.insert(key.clone())
        {
            self.plan.pack_state.temporary_claims.insert(key.clone());
        } else if old_owns
            && wanted.is_empty()
            && self.plan.pack_state.temporary_claims.remove(&key)
        {
            self.plan.pack_state.user_wanted.remove(&key);
        }
        let mut options: BTreeSet<_> = wanted
            .iter()
            .map(|want| Some(want.entry.sha256.clone()))
            .collect();
        let live_hash = live.map(|live| live.entry.sha256.clone());
        let local_change = live.is_some_and(|live| {
            old_owns
                && !group
                    .old
                    .iter()
                    .any(|old| same_hash(&old.entry.sha256, &live.entry.sha256))
        });
        let report_missing_player = wanted.is_empty()
            && matching_old.is_some()
            && live.is_some_and(|live| live.entry.enabled && !local_change);
        let saved_player_versions = self
            .current
            .pack_state
            .displaced_player_versions
            .get(&key)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| {
                self.check_displaced_object(
                    &entry_path(entry),
                    &entry.sha256,
                    report_missing_player,
                )
            })
            .collect::<Vec<_>>();
        let removed_deployed_version = live.is_some_and(|live| {
            transition.incoming.is_none()
                && !transition.detach
                && matching_old.is_some_and(|old| same_hash(&old.entry.sha256, &live.entry.sha256))
                && !wanted
                    .iter()
                    .any(|want| same_hash(&want.entry.sha256, &live.entry.sha256))
        });
        let deleted = live.is_none()
            && old_owns
            && !group.old.iter().any(|old| {
                self.current.pack_state.layers.get(&self.logical_spelling(&old.path))
                    .is_some_and(|layers| layers.iter().any(|layer| matches!(&layer.source, LayerSource::Member(id) if id == &old.member_id)))
            })
            && !wanted
                .iter()
                .any(|want| !group.old.iter().any(|old| old.member_id == want.member_id));
        let changed_deleted = deleted
            && matching_old.is_some_and(|old| {
                wanted.iter().any(|want| {
                    transition.artifacts(&want.member_id).is_some()
                        && three_way(
                            logical_path(&old.path),
                            Some(&old.entry.sha256),
                            Some(&want.entry.sha256),
                            None,
                        )
                        .conflicts
                        .iter()
                        .any(|conflict| conflict.kind == ConflictKind::RemovedVsModified)
                })
            });
        let changed_upstream = matching_old.is_some_and(|old| {
            wanted.iter().any(|want| {
                transition.artifacts(&want.member_id).is_some()
                    && !same_hash(&old.entry.sha256, &want.entry.sha256)
            })
        });
        let saved = previous_override
            .as_ref()
            .and_then(|record| {
                group
                    .old
                    .iter()
                    .find(|want| override_matches(record, &want.entry))
            })
            .filter(|want| self.check_displaced_object(&want.path, &want.entry.sha256, false));
        let override_hash = previous_override.as_ref().and_then(|record| {
            live.filter(|live| override_matches(record, &live.entry))
                .map(|live| live.entry.sha256.clone())
                .or_else(|| {
                    wanted
                        .iter()
                        .chain(saved)
                        .find(|want| override_matches(record, &want.entry))
                        .map(|want| want.entry.sha256.clone())
                })
        });
        let mut reason = None;
        let default;
        if detached {
            default = live_hash.clone();
        } else if deleted {
            default = None;
            if changed_deleted {
                reason = Some(VersionReason::RemovedVsModified);
            }
        } else if wanted.is_empty() {
            default = if let Some(player) = saved_player_versions.last().filter(|_| {
                matching_old.is_some()
                    && live.is_some_and(|live| live.entry.enabled && !local_change)
            }) {
                Some(player.sha256.clone())
            } else if personal
                || !old_owns
                || (matching_old.is_some()
                    && live.is_some_and(|live| local_change || !live.entry.enabled))
            {
                live_hash.clone()
            } else {
                None
            };
            if !personal
                && old_owns
                && matching_old.is_some()
                && live.is_some_and(|live| local_change || !live.entry.enabled)
            {
                reason = Some(VersionReason::ModifiedVsRemoved);
            }
        } else if let Some(hash) = override_hash.as_ref().filter(|hash| {
            live.is_none_or(|live| !live.untracked || same_hash(&live.entry.sha256, hash))
        }) {
            default = Some(hash.clone());
            if (transition.incoming.is_some() || removed_deployed_version)
                && options.iter().any(|option| option.as_ref() != Some(hash))
            {
                reason = Some(VersionReason::DifferentVersions);
            }
        } else if let Some(record) = &previous_override {
            default = live_hash
                .clone()
                .or_else(|| options.first().cloned().flatten());
            reason = Some(VersionReason::OverrideUnavailable);
            if !self.choices.versions.contains_key(identity) {
                self.plan.issues.push(Issue::MissingOverride {
                    identity: identity.clone(),
                    version_id: record.version_id.clone(),
                });
            }
        } else if options.len() > 1
            || removed_deployed_version
            || legacy_no_baseline && !options.contains(&live_hash)
            || (personal || local_change || installed_only)
                && live_hash.is_some()
                && !options.contains(&live_hash)
        {
            default = live_hash
                .clone()
                .or_else(|| options.first().cloned().flatten());
            if !local_change
                || changed_upstream
                || personal
                || installed_only
                || removed_deployed_version
                || options.len() > 1
            {
                reason = Some(VersionReason::DifferentVersions);
            }
        } else {
            default = options.first().cloned().flatten();
        }
        let choice = if let Some(reason) = reason {
            options.extend(
                group
                    .live
                    .iter()
                    .map(|live| Some(live.entry.sha256.clone())),
            );
            options.insert(default.clone());
            if reason == VersionReason::ModifiedVsRemoved {
                options.insert(None);
                options.extend(
                    saved_player_versions
                        .iter()
                        .map(|player| Some(player.sha256.clone())),
                );
            }
            let choice = self
                .choices
                .versions
                .get(identity)
                .cloned()
                .unwrap_or_else(|| default.clone());
            if !options.contains(&choice) {
                return Err(format!("Unavailable version choice for {identity:?}"));
            }
            self.plan.decisions.push(Decision::Version {
                identity: identity.clone(),
                reason,
                installed: live_hash.clone(),
                incoming: match wanted
                    .iter()
                    .map(|want| &want.entry.sha256)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .as_slice()
                {
                    [] if options.contains(&None) => Some(None),
                    [hash] => Some(Some((*hash).clone())),
                    _ => None,
                },
                options: options.into_iter().collect(),
                default,
                selected: choice.clone(),
            });
            if reason == VersionReason::DifferentVersions {
                self.plan.issues.push(Issue::VersionDifference {
                    identity: identity.clone(),
                });
            }
            choice
        } else {
            default
        };
        let Some(hash) = choice else {
            if let Some(live) = live.filter(|_| local_change) {
                self.displace_player_version(&key, live);
            }
            return Ok(None);
        };
        let declined_members: BTreeSet<_> = wanted
            .iter()
            .filter(|want| !same_hash(&want.entry.sha256, &hash))
            .map(|want| want.member_id.clone())
            .collect();
        let picked_live = group
            .live
            .iter()
            .find(|live| same_hash(&live.entry.sha256, &hash));
        let picked_want = wanted
            .iter()
            .chain(saved)
            .find(|want| same_hash(&want.entry.sha256, &hash));
        let picked_player = saved_player_versions
            .into_iter()
            .find(|player| same_hash(&player.sha256, &hash));
        if !declined_members.is_empty() {
            if reason != Some(VersionReason::DifferentVersions) {
                self.plan.issues.push(Issue::VersionDifference {
                    identity: identity.clone(),
                });
            }
            self.plan.pack_state.overrides.insert(
                key.clone(),
                PlayerOverride {
                    version_id: format!("sha256:{hash}"),
                    declined_members,
                },
            );
        } else {
            self.plan.pack_state.overrides.remove(&key);
        }
        let (mut entry, source) = if let Some(picked) = picked_live {
            if wanted.is_empty() && local_change {
                self.plan.pack_state.displaced_player_versions.remove(&key);
            }
            (picked.entry.clone(), FileSource::Live(picked.path.clone()))
        } else if let Some(player) = picked_player {
            let source = FileSource::Displaced(displaced_path(&player.sha256));
            if let Some(entries) = self.plan.pack_state.displaced_player_versions.get_mut(&key) {
                entries.retain(|entry| !same_hash(&entry.sha256, &player.sha256));
                if entries.is_empty() {
                    self.plan.pack_state.displaced_player_versions.remove(&key);
                }
            }
            (player, source)
        } else if let Some(picked) = picked_want {
            let displaced = displaced_path(&hash);
            let source = if self
                .observe(&displaced)
                .is_some_and(|found| same_hash(found, &hash))
            {
                FileSource::Displaced(displaced)
            } else {
                FileSource::Member {
                    member_id: picked.member_id.clone(),
                    path: picked.path.clone(),
                }
            };
            let mut entry = picked.entry.clone();
            if let Some(live) = live {
                entry.enabled = live.entry.enabled;
                entry.update_pinned = live.entry.update_pinned;
                entry.installed_as_dependency = live.entry.installed_as_dependency;
            }
            (entry, source)
        } else {
            return Err(format!("Selected content {hash} has no artifact"));
        };
        for dropped in group
            .live
            .iter()
            .filter(|live| !same_hash(&live.entry.sha256, &hash))
        {
            if (personal && !wanted.is_empty() || local_change || installed_only)
                && live.is_some_and(|live| live.path == dropped.path)
            {
                self.displace_player_version(&key, dropped);
            } else if wanted
                .iter()
                .any(|want| same_hash(&want.entry.sha256, &dropped.entry.sha256))
            {
                self.displace_file(
                    &dropped.entry.sha256,
                    FileSource::Live(dropped.path.clone()),
                );
            }
        }
        for want in wanted.iter().filter(|want| {
            transition.artifacts(&want.member_id).is_some()
                && !same_hash(&want.entry.sha256, &hash)
                && !group
                    .live
                    .iter()
                    .any(|live| same_hash(&live.entry.sha256, &want.entry.sha256))
        }) {
            self.displace_file(
                &want.entry.sha256,
                FileSource::Member {
                    member_id: want.member_id.clone(),
                    path: want.path.clone(),
                },
            );
        }
        entry.pack_managed =
            derive_pack_managed(identity, !wanted.is_empty(), &self.plan.pack_state);
        for want in wanted {
            if let Some(pin) = &want.pin {
                let version = entry
                    .provider
                    .as_ref()
                    .map(|origin| &origin.version_id)
                    .or(entry.version.as_ref());
                if !same_hash(&want.entry.sha256, &entry.sha256)
                    && (want.identity != content_identity(&entry) || version != Some(pin))
                {
                    self.plan.issues.push(Issue::PackPinNotMet {
                        member_id: want.member_id.clone(),
                        path: Some(want.path.clone()),
                        expected: pin.clone(),
                        actual: version.cloned(),
                    });
                }
            }
        }
        Ok(Some(Selected { entry, source }))
    }

    fn check_displaced_object(
        &mut self,
        path: &str,
        expected_sha256: &str,
        report_missing: bool,
    ) -> bool {
        let stored = displaced_path(expected_sha256);
        match self.observe(&stored) {
            Some(actual) if same_hash(actual, expected_sha256) => true,
            Some(_) => {
                self.plan.issues.push(Issue::MissingBytes {
                    path: path.to_owned(),
                    sha256: expected_sha256.to_owned(),
                });
                false
            }
            None => {
                if report_missing {
                    self.plan.issues.push(Issue::MissingBytes {
                        path: path.to_owned(),
                        sha256: expected_sha256.to_owned(),
                    });
                }
                false
            }
        }
    }

    fn displace_player_version(&mut self, key: &str, live: &Present) {
        let entries = self
            .plan
            .pack_state
            .displaced_player_versions
            .entry(key.into())
            .or_default();
        if !entries
            .iter()
            .any(|entry| same_hash(&entry.sha256, &live.entry.sha256))
        {
            let mut entry = live.entry.clone();
            entry.pack_managed = false;
            entries.push(entry);
        }
        self.displace_file(&live.entry.sha256, FileSource::Live(live.path.clone()));
    }
}

impl Plan {
    fn overrides_for_remaining(&mut self, groups: &BTreeMap<ContentIdentity, Group>) {
        self.pack_state.overrides.retain(|key, _| {
            groups.iter().any(|(id, group)| {
                !group.wanted.is_empty()
                    && (id.record_key() == *key
                        || group
                            .wanted
                            .iter()
                            .any(|want| want.identity.record_key() == *key))
            })
        });
    }
}

pub(super) fn derive_pack_managed(
    identity: &ContentIdentity,
    wanted: bool,
    state: &PackState,
) -> bool {
    wanted
        || state
            .overrides
            .get(&identity.record_key())
            .is_some_and(|record| {
                state
                    .members
                    .iter()
                    .any(|member| record.declined_members.contains(&member.member_id))
            })
}

fn override_matches(record: &PlayerOverride, entry: &InstalledMod) -> bool {
    record
        .version_id
        .strip_prefix("sha256:")
        .is_some_and(|hash| same_hash(hash, &entry.sha256))
        || entry
            .provider
            .as_ref()
            .is_some_and(|provider| provider.version_id == record.version_id)
        || entry.version.as_ref() == Some(&record.version_id)
}

fn is_hash(id: &ContentIdentity) -> bool {
    matches!(id, ContentIdentity::Sha256(_))
}

fn wants(
    member: &PackMember,
    entries: &[InstalledMod],
    current: &[InstalledMod],
    projects: &BTreeMap<String, BTreeSet<ContentIdentity>>,
) -> Vec<Want> {
    member
        .baseline
        .iter()
        .filter(|file| is_content_path(&file.path))
        .map(|file| {
            let exact = |entry: &&InstalledMod| {
                same_hash(&entry.sha256, &file.sha256)
                    && tracked_content_type(&file.path) == Some(entry.content_type.as_str())
            };
            let same_path = |entry: &&InstalledMod| {
                fold_path_case(logical_path(&entry_path(entry)))
                    == fold_path_case(logical_path(&file.path))
            };
            let found = entries
                .iter()
                .find(|entry| exact(entry) && same_path(entry))
                .or_else(|| {
                    current
                        .iter()
                        .find(|entry| exact(entry) && same_path(entry))
                })
                .or_else(|| entries.iter().chain(current).find(exact));
            let mut entry = found
                .cloned()
                .unwrap_or_else(|| bare_entry(&file.path, &file.sha256));
            entry.filename = logical_path(&file.path)
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .into();
            entry.enabled = !is_disabled(&file.path);
            entry.sha256.make_ascii_lowercase();
            let identity = file
                .project
                .as_ref()
                .zip(file.provider.as_ref())
                .map(|(project, provider)| project_identity(provider, project))
                .or_else(|| found.map(content_identity))
                .or_else(|| {
                    // A lazy base has only paths and hashes. Its live
                    // manifest can still name the project after a local
                    // edit changes the file's hash.
                    if member.role != PackRole::Base || file.project.is_some() {
                        return None;
                    }
                    current
                        .iter()
                        .filter(same_path)
                        .map(content_identity)
                        .find(|identity| !is_hash(identity))
                })
                .or_else(|| {
                    file.project.as_ref().and_then(|project| {
                        let matching = projects.get(project)?;
                        (matching.len() == 1)
                            .then(|| matching.first().cloned())
                            .flatten()
                    })
                })
                .unwrap_or_else(|| ContentIdentity::Sha256(file.sha256.to_ascii_lowercase()));
            if found.is_none() {
                set_project_identity(&mut entry, &identity, file.version_id.as_deref());
            }
            Want {
                member_id: member.member_id.clone(),
                path: file.path.clone(),
                entry,
                identity,
                pin: file.version_id.clone(),
            }
        })
        .collect()
}

pub(crate) fn is_content_path(path: &str) -> bool {
    let path = logical_path(path);
    path.split_once('/').is_some_and(|(_, name)| {
        !name.contains('/')
            && match tracked_content_type(&fold_path_case(path)) {
                Some("mod") => name.to_ascii_lowercase().ends_with(".jar"),
                Some("shader") | Some("resourcepack") | Some("datapack") => {
                    name.to_ascii_lowercase().ends_with(".zip")
                }
                _ => false,
            }
    })
}

pub(super) fn bare_entry(path: &str, hash: &str) -> InstalledMod {
    InstalledMod {
        provider: None,
        filename: logical_path(path)
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .into(),
        registry_id: None,
        modrinth_id: None,
        source: "manual".into(),
        source_url: None,
        version: None,
        sha256: hash.into(),
        hash_verified: false,
        installed_at: String::new(),
        java_packages: Vec::new(),
        mod_jar_id: None,
        provided_mod_ids: Vec::new(),
        enabled: !is_disabled(path),
        content_type: tracked_content_type(&fold_path_case(path))
            .unwrap_or("mod")
            .into(),
        update_pinned: false,
        pack_managed: false,
        installed_as_dependency: false,
        depends_on: Vec::new(),
        optional_deps: Vec::new(),
        incompatible_deps: Vec::new(),
        content_item_id: None,
        object_sha256: None,
    }
}

fn set_project_identity(
    entry: &mut InstalledMod,
    identity: &ContentIdentity,
    version: Option<&str>,
) {
    match identity {
        ContentIdentity::Project(project) => entry.registry_id = Some(project.clone()),
        ContentIdentity::ProviderProject { provider, project } => {
            if provider == "modrinth" {
                entry.modrinth_id = Some(project.clone());
            }
            entry.provider = Some(ProviderOrigin {
                provider_id: provider.clone(),
                project_id: project.clone(),
                version_id: version.unwrap_or_default().into(),
            });
        }
        ContentIdentity::Sha256(_) => {}
    }
}
