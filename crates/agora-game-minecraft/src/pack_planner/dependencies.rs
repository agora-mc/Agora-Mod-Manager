use crate::health::dependency_ops::{
    installed_mod_ids, is_platform_dependency, DependencyImportance, ProvidedModSource,
};
use crate::health::version_match::{evaluate_requirement, RequirementEvaluation};
use crate::health::{
    effective_incompatibility_decls, incompatibility_verdict, IncompatibilityVerdict,
};

use super::content::{derive_pack_managed, Present};
use super::*;

type CapabilityIndex<'a> = BTreeMap<String, Vec<Capability<'a>>>;

struct Capability<'a> {
    filename: &'a str,
    version: Option<&'a str>,
}

impl Planner<'_> {
    pub(super) fn retain_dependencies(
        &mut self,
        entries: &mut Vec<InstalledMod>,
        mut removable: Vec<Present>,
    ) -> Vec<(InstalledMod, String)> {
        let mut retained = Vec::new();
        removable.sort_by(|a, b| a.path.cmp(&b.path));
        // Only pull a previously deployed file back when it satisfies a currently
        // broken required edge. Repeating reaches dependencies of retained mods.
        while let Some((index, required_by, dependency)) = self.next_retention(entries, &removable)
        {
            let Present {
                mut entry, path, ..
            } = removable.remove(index);
            entry.pack_managed =
                derive_pack_managed(&content_identity(&entry), false, &self.plan.pack_state);
            entry.installed_as_dependency = true;
            self.plan.issues.push(Issue::RetainedDependency {
                path: path.clone(),
                required_by,
                dependency,
            });
            entries.push(entry.clone());
            retained.push((entry, path));
        }
        retained
    }

    fn next_retention(
        &self,
        entries: &[InstalledMod],
        removable: &[Present],
    ) -> Option<(usize, String, String)> {
        let capabilities = self.capabilities(entries);
        for entry in entries.iter().filter(|entry| active_mod(entry)) {
            for (dependency, problem) in self.required_problems(entry, &capabilities) {
                if problem == Problem::Unknown {
                    continue;
                }
                for (index, candidate) in removable
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| active_mod(&item.entry))
                {
                    let single = self.capabilities(std::slice::from_ref(&candidate.entry));
                    let helps = self
                        .requirement_problem(entry, &dependency, &single)
                        .is_none();
                    if helps {
                        return Some((index, entry_path(entry), dependency));
                    }
                }
            }
        }
        None
    }

    pub(super) fn check_dependencies(&mut self, entries: &[InstalledMod]) {
        let capabilities = self.capabilities(entries);
        let mut issues = Vec::new();
        for entry in entries.iter().filter(|entry| active_mod(entry)) {
            let path = entry_path(entry);
            let metadata = metadata(&self.current, entry);
            if metadata.is_none()
                && entry.mod_jar_id.is_none()
                && entry.provided_mod_ids.is_empty()
                && entry.depends_on.is_empty()
                && entry.optional_deps.is_empty()
                && entry.incompatible_deps.is_empty()
            {
                issues.push(Issue::CannotVerify {
                    path: path.clone(),
                    dependency: None,
                });
            }
            for (dependency, problem) in self.required_problems(entry, &capabilities) {
                issues.push(match problem {
                    Problem::Missing | Problem::WrongVersion => Issue::RequiredDependency {
                        path: path.clone(),
                        dependency,
                        wrong_version: problem == Problem::WrongVersion,
                    },
                    Problem::Unknown => Issue::CannotVerify {
                        path: path.clone(),
                        dependency: Some(dependency),
                    },
                });
            }
            // A declaration only applies inside its own version range, and a
            // range Agora cannot interpret is "could not tell", not broken.
            // Soft declarations (Fabric `conflicts`, the legacy flat list) never
            // block a review; the health check warns about those.
            if let Some(jar) = metadata {
                for declaration in effective_incompatibility_decls(jar) {
                    if !declaration.source.is_hard() {
                        continue;
                    }
                    let incompatible = self.normalize_id(&declaration.mod_id);
                    let providers = capabilities
                        .get(&incompatible)
                        .map_or(&[][..], Vec::as_slice)
                        .iter()
                        .filter(|provider| provider.filename != entry.filename)
                        .collect::<Vec<_>>();
                    if providers.is_empty() {
                        continue;
                    }
                    let mut cannot_tell = false;
                    let mut applies = false;
                    for provider in providers {
                        match incompatibility_verdict(&declaration, provider.version) {
                            IncompatibilityVerdict::Applies => applies = true,
                            IncompatibilityVerdict::CannotTell => cannot_tell = true,
                            IncompatibilityVerdict::DoesNotApply => {}
                        }
                    }
                    if applies {
                        issues.push(Issue::DeclaredIncompatibility {
                            path: path.clone(),
                            incompatible,
                        });
                    } else if cannot_tell {
                        issues.push(Issue::CannotVerify {
                            path: path.clone(),
                            dependency: Some(incompatible),
                        });
                    }
                }
            }
        }
        self.plan.issues.extend(issues);
    }

    fn capabilities<'a>(&self, entries: &'a [InstalledMod]) -> CapabilityIndex<'a>
    where
        Self: 'a,
    {
        let mut index = CapabilityIndex::new();
        for entry in entries.iter().filter(|entry| active_mod(entry)) {
            let metadata = metadata(&self.current, entry);
            let version = metadata
                .and_then(|metadata| metadata.mod_version.as_deref())
                .or(entry.version.as_deref());
            let ids = installed_mod_ids(entry, self.current.aliases);
            let mut structured = BTreeSet::new();
            if let Some(metadata) = metadata {
                for provided in &metadata.provided_mods {
                    let id = self.normalize_id(&provided.mod_id);
                    structured.insert(id.clone());
                    let version = provided.version.as_deref().or_else(|| {
                        (provided.source != ProvidedModSource::NestedJar)
                            .then_some(version)
                            .flatten()
                    });
                    index.entry(id).or_default().push(Capability {
                        filename: &entry.filename,
                        version,
                    });
                }
                if let Some(primary) = &metadata.mod_jar_id {
                    let id = self.normalize_id(primary);
                    structured.insert(id.clone());
                    index.entry(id).or_default().push(Capability {
                        filename: &entry.filename,
                        version,
                    });
                }
            }
            for id in ids {
                if !structured.contains(&id) {
                    let version = entry
                        .mod_jar_id
                        .as_ref()
                        .is_some_and(|primary| self.normalize_id(primary) == id)
                        .then_some(version)
                        .flatten();
                    index.entry(id).or_default().push(Capability {
                        filename: &entry.filename,
                        version,
                    });
                }
            }
        }
        index
    }

    fn required_problems(
        &self,
        entry: &InstalledMod,
        capabilities: &CapabilityIndex<'_>,
    ) -> Vec<(String, Problem)> {
        let jar = metadata(&self.current, entry);
        let required = entry
            .depends_on
            .iter()
            .chain(jar.into_iter().flat_map(|jar| jar.depends_on.iter()))
            .map(String::as_str)
            .chain(
                jar.into_iter()
                    .flat_map(|jar| jar.dependency_decls.iter())
                    .filter(|declaration| declaration.importance == DependencyImportance::Required)
                    .map(|declaration| declaration.target_id.as_str()),
            )
            .map(|id| self.normalize_id(id))
            .collect::<BTreeSet<_>>();
        required
            .into_iter()
            .filter_map(|id| {
                let problem = self.requirement_problem(entry, &id, capabilities)?;
                Some((id, problem))
            })
            .collect()
    }

    fn requirement_problem(
        &self,
        entry: &InstalledMod,
        id: &str,
        capabilities: &CapabilityIndex<'_>,
    ) -> Option<Problem> {
        let runtime = self.current.runtime;
        let platform = is_platform_dependency(
            id,
            runtime.loader.as_deref().unwrap_or_default(),
            runtime.loader_version.as_deref().unwrap_or_default(),
        );
        let providers = capabilities.get(id).map_or(&[][..], Vec::as_slice);
        if providers.is_empty() && !platform {
            return Some(Problem::Missing);
        }
        let platform_version = match id {
            "minecraft" => runtime.minecraft.as_deref(),
            "fabricloader" | "fabric_loader" | "quilt_loader" | "quilt-loader" | "forge"
            | "neoforge" => runtime
                .loader_version
                .as_deref()
                .filter(|version| !version.is_empty()),
            _ => None,
        };
        metadata(&self.current, entry)
            .into_iter()
            .flat_map(|jar| &jar.dependency_decls)
            .filter(|declaration| {
                declaration.importance == DependencyImportance::Required
                    && self.normalize_id(&declaration.target_id) == id
                    && !declaration.version_ranges.is_empty()
            })
            .filter_map(|declaration| {
                let versions = providers
                    .iter()
                    .map(|provider| provider.version)
                    .chain(platform.then_some(platform_version));
                let mut unknown = false;
                for version in versions {
                    match version.map(|version| evaluate_requirement(declaration, version)) {
                        Some(RequirementEvaluation::Satisfied) => return None,
                        Some(RequirementEvaluation::Unsatisfied) => {}
                        _ => unknown = true,
                    }
                }
                Some(if unknown {
                    Problem::Unknown
                } else {
                    Problem::WrongVersion
                })
            })
            .max()
    }

    fn normalize_id(&self, id: &str) -> String {
        self.current
            .aliases
            .resolve_or_self(id)
            .to_ascii_lowercase()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Problem {
    Unknown,
    Missing,
    WrongVersion,
}

fn active_mod(entry: &InstalledMod) -> bool {
    entry.enabled && entry.content_type == "mod"
}

fn metadata<'a>(state: &CurrentState<'a>, entry: &InstalledMod) -> Option<&'a JarDeps> {
    state.jar_metadata.get(&entry.sha256)
}
