use super::content::is_content_path;
use super::*;

impl Planner<'_> {
    pub(super) fn plan_files(&mut self, transition: &Transition<'_>) -> Result<(), String> {
        let old = file_members(&self.current.pack_state.members);
        let new = file_members(&self.plan.pack_state.members);
        let paths: BTreeSet<_> = old
            .keys()
            .chain(new.keys())
            .chain(self.current.pack_state.layers.keys())
            .filter(|path| !is_content_path(path))
            .cloned()
            .collect();
        for path in paths {
            if is_state_path(&path)
                || agora_game_api::RelPath::strict(path.as_str()).is_err()
                || self
                    .current
                    .pack_state
                    .layers
                    .get(&path)
                    .is_some_and(|layers| {
                        layers
                            .iter()
                            .any(|layer| !safe_hash_component(&layer.sha256))
                    })
            {
                return Err(format!("Invalid pack layer path {path}"));
            }
            let live = self.observe(&path).map(str::to_owned);
            let prior_members = old.get(&path).map(Vec::as_slice).unwrap_or_default();
            let next_members = new.get(&path).map(Vec::as_slice).unwrap_or_default();
            let stored_layers = self.current.pack_state.layers.get(&path);
            let mut layers = layers_before(prior_members, stored_layers, live.as_deref());
            let prior_top = layers.last().cloned();
            let is_changing = |layer: &FileLayer| matches!(&layer.source, LayerSource::Member(id) if transition.updates_member(id) || transition.artifacts(id).is_some());
            let primary = layers
                .iter()
                .rev()
                .find(|layer| is_changing(layer))
                .or_else(|| next_members.iter().rev().find(|layer| is_changing(layer)))
                .map(|layer| layer.source.clone());
            let member_id = match &primary {
                Some(LayerSource::Member(id)) => Some(id.as_str()),
                _ => None,
            };
            layers.retain_mut(|layer| {
                if !is_changing(layer) || Some(&layer.source) == primary.as_ref() {
                    return true;
                }
                if let Some(next) = next_members.iter().find(|next| next.source == layer.source) {
                    layer.clone_from(next);
                    true
                } else {
                    false
                }
            });
            for next in next_members
                .iter()
                .filter(|layer| is_changing(layer) && Some(&layer.source) != primary.as_ref())
            {
                if !layers.iter().any(|layer| layer.source == next.source) {
                    layers.push(next.clone());
                }
            }
            let prior = member_id.and_then(|id| member_layer(prior_members, id));
            let next = member_id.and_then(|id| member_layer(next_members, id));
            let in_stack = prior
                .and_then(|prior| layers.iter().position(|layer| layer.source == prior.source));
            let changed_top = in_stack == layers.len().checked_sub(1) && in_stack.is_some();
            let removed_under_edit = next.is_none()
                && in_stack.is_some()
                && in_stack == layers.len().checked_sub(2)
                && prior_top
                    .as_ref()
                    .is_some_and(|top| top.source == LayerSource::Player);
            if let Some(index) = in_stack {
                if let Some(next) = next {
                    layers[index] = next.clone();
                } else if transition.detach && changed_top && live.is_some() {
                    layers[index] = player_layer(live.as_deref().unwrap_or_default());
                } else {
                    layers.remove(index);
                }
            } else if let Some(next) = next {
                layers.push(next.clone());
            }
            let target = layers.last().map(|layer| layer.sha256.clone());
            let (default, alternative) = if prior.is_none() && next.is_some() {
                let merge = three_way(
                    &path,
                    None,
                    target.as_deref(),
                    live.as_deref().map(|hash| (path.as_str(), hash)),
                );
                let reason = merge.conflicts.first().map(|conflict| {
                    if prior_members.is_empty()
                        && transition
                            .previous
                            .is_some_and(|member| member.baseline.is_empty())
                    {
                        conflict.kind.clone()
                    } else {
                        ConflictKind::AddedVsAdded
                    }
                });
                if let Some(reason) = reason {
                    (live.clone(), Some((target, reason)))
                } else {
                    (target, None)
                }
            } else if transition.detach || prior.is_none() {
                (live.clone(), None)
            } else if !changed_top {
                // A shadowed member can change its contribution without replacing
                // the deployed layer. If a player layer is on top, offer the new
                // bytes when that member updates its file.
                if let Some((prior, next)) = prior.zip(next).filter(|(prior, next)| {
                    prior_top
                        .as_ref()
                        .is_some_and(|top| top.source == LayerSource::Player)
                        && !same_hash(&prior.sha256, &next.sha256)
                        && live
                            .as_deref()
                            .is_none_or(|hash| !same_hash(hash, &next.sha256))
                }) {
                    let merge = three_way(
                        &path,
                        Some(&prior.sha256),
                        Some(&next.sha256),
                        live.as_deref().map(|hash| (path.as_str(), hash)),
                    );
                    let reason = merge
                        .conflicts
                        .first()
                        .map_or(ConflictKind::BothModified, |conflict| conflict.kind.clone());
                    (live.clone(), Some((Some(next.sha256.clone()), reason)))
                } else if removed_under_edit {
                    let restore = layers
                        .iter()
                        .rev()
                        .nth(1)
                        .filter(|layer| live.as_ref() != Some(&layer.sha256))
                        .map(|layer| (Some(layer.sha256.clone()), ConflictKind::ModifiedVsRemoved));
                    (live.clone(), restore)
                } else {
                    (live.clone(), None)
                }
            } else {
                let merge = three_way(
                    &path,
                    prior.map(|layer| layer.sha256.as_str()),
                    target.as_deref(),
                    live.as_deref().map(|hash| (path.as_str(), hash)),
                );
                if let Some(conflict) = merge.conflicts.first() {
                    (live.clone(), Some((target, conflict.kind.clone())))
                } else if merge.actions.iter().any(|action| {
                    matches!(
                        action.kind,
                        crate::pack_merge::PlanActionKind::Add
                            | crate::pack_merge::PlanActionKind::Remove
                            | crate::pack_merge::PlanActionKind::Update
                            | crate::pack_merge::PlanActionKind::UpdateKeepDisabled
                    )
                }) {
                    (target, None)
                } else {
                    (live.clone(), None)
                }
            };

            let chosen = if let Some((alternative, reason)) = alternative {
                let chosen = self
                    .choices
                    .files
                    .get(&path)
                    .cloned()
                    .unwrap_or_else(|| default.clone());
                if chosen != default && chosen != alternative {
                    return Err(format!("Unavailable file choice for {path}"));
                }
                self.plan.decisions.push(Decision::File {
                    path: path.clone(),
                    reason,
                    options: vec![default.clone(), alternative],
                    default,
                    selected: chosen.clone(),
                });
                chosen
            } else {
                default
            };
            // Preserve an observed player edit, even when the player chooses to
            // deploy a member layer now. It can become the next layer later.
            if let Some(hash) = &live {
                let already_layered = layers.iter().any(|layer| same_hash(&layer.sha256, hash));
                let edited = prior_top
                    .as_ref()
                    .is_none_or(|layer| !same_hash(&layer.sha256, hash));
                if !already_layered && (edited || chosen.as_ref() == Some(hash)) {
                    layers.push(player_layer(hash));
                }
            }
            let selected_layer = chosen.as_ref().and_then(|hash| {
                layers
                    .iter()
                    .rposition(|layer| same_hash(&layer.sha256, hash))
                    .map(|index| {
                        let layer = layers.remove(index);
                        layers.push(layer.clone());
                        layer
                    })
            });
            let contested = layers
                .iter()
                .any(|layer| matches!(layer.source, LayerSource::Member(_)));
            if contested {
                for layer in &layers {
                    if chosen
                        .as_ref()
                        .is_some_and(|hash| same_hash(hash, &layer.sha256))
                    {
                        continue;
                    }
                    if live
                        .as_ref()
                        .is_some_and(|hash| same_hash(hash, &layer.sha256))
                    {
                        self.displace_file(&layer.sha256, FileSource::Live(path.clone()));
                    } else if let LayerSource::Member(member_id) = &layer.source {
                        if transition.artifacts(member_id).is_some() {
                            self.displace_file(
                                &layer.sha256,
                                FileSource::Member {
                                    member_id: member_id.clone(),
                                    path: path.clone(),
                                },
                            );
                        }
                    }
                }
            }
            self.plan.pack_state.layers.remove(&path);
            if contested && layers.len() > 1 {
                self.plan.pack_state.layers.insert(path.clone(), layers);
            }
            if let Some(hash) = chosen {
                let source = if live.as_ref() == Some(&hash) {
                    FileSource::Live(path.clone())
                } else {
                    let displaced = displaced_path(&hash);
                    if self
                        .observe(&displaced)
                        .is_some_and(|actual| same_hash(actual, &hash))
                    {
                        FileSource::Displaced(displaced)
                    } else if let Some(FileLayer {
                        source: LayerSource::Member(member_id),
                        ..
                    }) = selected_layer
                    {
                        FileSource::Member {
                            member_id,
                            path: path.clone(),
                        }
                    } else {
                        self.plan.issues.push(Issue::MissingBytes {
                            path: path.clone(),
                            sha256: hash,
                        });
                        continue;
                    }
                };
                self.plan.files.insert(
                    path,
                    DesiredFile {
                        sha256: hash,
                        source,
                    },
                );
            } else {
                self.plan.files.remove(&path);
            }
        }
        Ok(())
    }

    pub(super) fn displace_file(&mut self, hash: &str, source: FileSource) {
        if !safe_hash_component(hash) {
            return;
        }
        let displaced = displaced_path(hash);
        if !self
            .observe(&displaced)
            .is_some_and(|existing| same_hash(existing, hash))
        {
            self.plan.displace.entry(hash.into()).or_insert(source);
        }
    }
}

fn file_members(members: &[PackMember]) -> BTreeMap<String, Vec<FileLayer>> {
    let mut files = BTreeMap::<String, Vec<FileLayer>>::new();
    for member in members {
        for file in &member.baseline {
            if !is_content_path(&file.path) {
                files.entry(file.path.clone()).or_default().push(FileLayer {
                    source: LayerSource::Member(member.member_id.clone()),
                    sha256: file.sha256.clone(),
                });
            }
        }
    }
    files
}

fn layers_before(
    members: &[FileLayer],
    stored: Option<&Vec<FileLayer>>,
    live: Option<&str>,
) -> Vec<FileLayer> {
    if let Some(stored) = stored {
        let mut layers: Vec<_> = members
            .iter()
            .filter(|member| !stored.iter().any(|layer| layer.source == member.source))
            .cloned()
            .collect();
        layers.extend(stored.iter().cloned());
        return layers;
    }
    let mut layers = members.to_vec();
    if let Some(hash) = live {
        if let Some(index) = layers
            .iter()
            .rposition(|layer| same_hash(&layer.sha256, hash))
        {
            let deployed = layers.remove(index);
            layers.push(deployed);
        } else if members.is_empty() {
            layers.push(player_layer(hash));
        }
    }
    layers
}

fn member_layer<'a>(layers: &'a [FileLayer], id: &str) -> Option<&'a FileLayer> {
    layers
        .iter()
        .find(|layer| matches!(&layer.source, LayerSource::Member(member) if member == id))
}

fn player_layer(hash: &str) -> FileLayer {
    FileLayer {
        source: LayerSource::Player,
        sha256: hash.into(),
    }
}
