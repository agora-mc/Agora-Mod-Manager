//! Game registry and install identification (MASTER_SPEC §26.3, §26.11).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use agora_game_api::{
    fold_path_case, Condition, FrameworkId, GameDefinition, GameId, GameInstall, GamePackage,
    GamePath, InstallId, InstallKind, LinuxToolBuild, LoadOrderFormat, RelPath, RuntimeIdentity,
    StoreId, ToolId, UserFileStrategy, GAME_API_VERSION,
};
use serde::{Deserialize, Serialize};

pub mod inherit;
pub mod scripted;
pub mod validate;
pub use inherit::{PackageInput, ResolvedPackage};

use crate::ctx::Ctx;
use crate::error::{LauncherError, LauncherResult};
use crate::game_discovery::{DiscoveredInstall, DiscoveryReport};
use crate::game_hooks::{CatalogEvent, CompiledServices, InstanceBackend, InstanceBackends};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PackageSource {
    Compiled { crate_name: String },
    Plugin { plugin_id: String },
}

/// A pure declarative package defined from deserialized JSON data.
#[derive(Debug, Clone)]
pub struct DeclarativePackage(pub agora_game_api::PackageDefinition);

impl GamePackage for DeclarativePackage {
    fn definition(&self) -> &agora_game_api::PackageDefinition {
        &self.0
    }

    fn recognize_download(
        &self,
        game: &GameId,
        _file_name: &str,
        entries: &[String],
    ) -> Option<agora_game_api::DownloadRecognition> {
        let definition = self
            .0
            .games
            .iter()
            .find(|definition| &definition.id == game)?;
        let layout = definition.content_layout.as_ref()?;
        crate::download_watch::recognize_with_layout(entries, layout)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GameRegistryError {
    #[error("package {package_id} api_range {api_range} does not match GAME_API_VERSION {current_version}")]
    IncompatibleApiRange {
        package_id: String,
        api_range: semver::VersionReq,
        current_version: semver::Version,
    },
    #[error("package {package_id} defines no games")]
    NoGamesDefined { package_id: String },
    #[error("game id {game_id} is already registered")]
    GameAlreadyRegistered { game_id: GameId },
    #[error("game id {game_id} is reserved by an installed plugin that could not be loaded")]
    GameReservedByBlockedPlugin { game_id: GameId },
    #[error(
        "store product ({store}, {product}) is reserved by an installed plugin that could not be loaded"
    )]
    StoreProductReservedByBlockedPlugin { store: StoreId, product: String },
    #[error("store product ({store}, {product}) is already claimed by game {claimed_by}")]
    StoreProductAlreadyClaimed {
        store: StoreId,
        product: String,
        claimed_by: GameId,
    },
    #[error("framework {framework_id} names undefined game {game_id}")]
    UndefinedGameInFramework {
        framework_id: FrameworkId,
        game_id: GameId,
    },
    #[error("framework {framework_id} has an invalid detection: {reason}")]
    InvalidFrameworkDetection {
        framework_id: FrameworkId,
        reason: String,
    },
    #[error("tool {tool_id} names undefined game {game_id}")]
    UndefinedGameInTool { tool_id: ToolId, game_id: GameId },
    #[error("tool {tool_id} has an invalid linux_build: {reason}")]
    InvalidLinuxToolBuild { tool_id: ToolId, reason: String },
    #[error("game {game_id} plugin_list.user_file '{user_file}' names no user_files mapping")]
    PluginListUserFileNotFound { game_id: GameId, user_file: RelPath },
    #[error("game {game_id} save_location.ini '{user_file}' names no user_files mapping for one of its stores")]
    SaveLocationUserFileNotFound { game_id: GameId, user_file: RelPath },
    #[error("game {game_id} has an invalid save_location: {reason}")]
    InvalidSaveLocation { game_id: GameId, reason: String },
    #[error("game {game_id} has an invalid ini_check: {reason}")]
    InvalidIniCheck { game_id: GameId, reason: String },
    #[error("game {game_id} has an invalid plugin_list: {reason}")]
    InvalidPluginList { game_id: GameId, reason: String },
    #[error("game {game_id} has an invalid load order: {reason}")]
    InvalidLoadOrder { game_id: GameId, reason: String },
    #[error("game {game_id} has an invalid launch alternative: {reason}")]
    InvalidLaunchAlternative { game_id: GameId, reason: String },
    #[error("game {game_id} has an invalid import id: {reason}")]
    InvalidImportId { game_id: GameId, reason: String },
    #[error("game {game_id} has an invalid snapshot folder list: {reason}")]
    InvalidSnapshotScope { game_id: GameId, reason: String },
    #[error("import id {import_id} for {manager} is already claimed by game {claimed_by}")]
    ImportIdAlreadyClaimed {
        manager: String,
        import_id: String,
        claimed_by: GameId,
    },
}

/// Whether a condition is a `present` with nothing to look for, which would silently never match.
fn condition_names_no_path(condition: &Condition) -> bool {
    match condition {
        Condition::Present(path) => path.as_str().is_empty(),
        _ => false,
    }
}

fn validate_linux_build(build: &LinuxToolBuild) -> Result<(), String> {
    match build {
        LinuxToolBuild::Argument { flag, .. } if flag.trim().is_empty() => {
            Err("flag must not be empty".into())
        }
        LinuxToolBuild::Argument { .. } => Ok(()),
        LinuxToolBuild::Json { path, game, output } => {
            RelPath::strict(path)
                .map_err(|error| format!("path must be strictly relative: {error}"))?;
            for (field, keys) in [("game", game), ("output", output)] {
                if keys.is_empty() || keys.iter().any(String::is_empty) {
                    return Err(format!(
                        "{field} must be a non-empty list of non-empty JSON keys"
                    ));
                }
            }
            Ok(())
        }
    }
}

pub struct GameRegistry {
    packages: Vec<(PackageSource, Arc<dyn GamePackage>)>,
    games: BTreeMap<GameId, (usize, GameDefinition)>,
    store_products: HashMap<(StoreId, String), GameId>,
    /// In registration order, which is the order catalogs load and providers list.
    services: Vec<Arc<dyn CompiledServices>>,
}

#[derive(Default)]
pub struct GameRegistryBuilder {
    packages: Vec<(PackageSource, Arc<dyn GamePackage>)>,
    games: BTreeMap<GameId, (usize, GameDefinition)>,
    store_products: HashMap<(StoreId, String), GameId>,
    /// Game IDs and store products still held by an installed plugin whose
    /// claims are reserved for this session.
    reserved_games: BTreeSet<GameId>,
    reserved_store_products: BTreeSet<(StoreId, String)>,
    services: Vec<Arc<dyn CompiledServices>>,
}

impl GameRegistryBuilder {
    /// Reserve the game IDs and store products of a package skipped during loading.
    pub fn reserve_blocked(&mut self, package: &agora_game_api::PackageDefinition) {
        for game in &package.games {
            self.reserved_games.insert(game.id.clone());
            for store in &game.stores {
                self.reserved_store_products
                    .insert((store.store.clone(), store.product.clone()));
            }
        }
    }

    /// Register a compiled package together with the services it still
    /// provides through core's own types. Validated exactly like [`Self::add`];
    /// a refused package attaches no services.
    pub fn add_compiled(
        &mut self,
        crate_name: &str,
        package: Arc<dyn GamePackage>,
        services: Arc<dyn CompiledServices>,
    ) -> Result<(), GameRegistryError> {
        self.add(
            PackageSource::Compiled {
                crate_name: crate_name.to_string(),
            },
            package,
        )?;
        self.services.push(services);
        Ok(())
    }

    pub fn add(
        &mut self,
        source: PackageSource,
        package: Arc<dyn GamePackage>,
    ) -> Result<(), GameRegistryError> {
        let def = package.definition();

        // 1. API range check
        if !def.api_range.matches(&GAME_API_VERSION) {
            return Err(GameRegistryError::IncompatibleApiRange {
                package_id: def.id.clone(),
                api_range: def.api_range.clone(),
                current_version: GAME_API_VERSION,
            });
        }

        // 2. Defines no game
        if def.games.is_empty() {
            return Err(GameRegistryError::NoGamesDefined {
                package_id: def.id.clone(),
            });
        }

        // 3. Game IDs check (against reserved, existing and intra-package)
        let mut new_game_ids = BTreeSet::new();
        for game in &def.games {
            if self.reserved_games.contains(&game.id) {
                return Err(GameRegistryError::GameReservedByBlockedPlugin {
                    game_id: game.id.clone(),
                });
            }
            if self.games.contains_key(&game.id) || !new_game_ids.insert(game.id.clone()) {
                return Err(GameRegistryError::GameAlreadyRegistered {
                    game_id: game.id.clone(),
                });
            }
        }

        // 4. (store, product) claims check
        let mut new_store_claims: HashMap<(StoreId, String), GameId> = HashMap::new();
        for game in &def.games {
            for store_id in &game.stores {
                let key = (store_id.store.clone(), store_id.product.clone());
                if self.reserved_store_products.contains(&key) {
                    return Err(GameRegistryError::StoreProductReservedByBlockedPlugin {
                        store: store_id.store.clone(),
                        product: store_id.product.clone(),
                    });
                }
                if let Some(claimed_by) = self.store_products.get(&key) {
                    return Err(GameRegistryError::StoreProductAlreadyClaimed {
                        store: store_id.store.clone(),
                        product: store_id.product.clone(),
                        claimed_by: claimed_by.clone(),
                    });
                }
                if let Some(claimed_by) = new_store_claims.get(&key) {
                    return Err(GameRegistryError::StoreProductAlreadyClaimed {
                        store: store_id.store.clone(),
                        product: store_id.product.clone(),
                        claimed_by: claimed_by.clone(),
                    });
                }
                new_store_claims.insert(key, game.id.clone());
            }
        }

        // 4b. Import ids are real, and name one game each. A manager that names two games
        // would make an import pick one without telling the user.
        for game in &def.games {
            for (manager, import_id) in &game.import_ids {
                if manager.trim().is_empty() || manager.trim() != manager {
                    return Err(GameRegistryError::InvalidImportId {
                        game_id: game.id.clone(),
                        reason: format!(
                            "the manager name '{manager}' is empty or has surrounding space"
                        ),
                    });
                }
                if import_id.trim().is_empty() || import_id.trim() != import_id {
                    return Err(GameRegistryError::InvalidImportId {
                        game_id: game.id.clone(),
                        reason: format!(
                            "the {manager} id '{import_id}' is empty or has surrounding space"
                        ),
                    });
                }
                for (other_id, (_, other)) in &self.games {
                    for (other_manager, other_import) in &other.import_ids {
                        if other_manager.eq_ignore_ascii_case(manager)
                            && other_import.eq_ignore_ascii_case(import_id)
                        {
                            return Err(GameRegistryError::ImportIdAlreadyClaimed {
                                manager: manager.clone(),
                                import_id: import_id.clone(),
                                claimed_by: other_id.clone(),
                            });
                        }
                    }
                }
                for other in &def.games {
                    if other.id == game.id {
                        continue;
                    }
                    for (other_manager, other_import) in &other.import_ids {
                        if other_manager.eq_ignore_ascii_case(manager)
                            && other_import.eq_ignore_ascii_case(import_id)
                        {
                            return Err(GameRegistryError::ImportIdAlreadyClaimed {
                                manager: manager.clone(),
                                import_id: import_id.clone(),
                                claimed_by: other.id.clone(),
                            });
                        }
                    }
                }
            }
        }

        // 4c. A declared snapshot folder list stays inside the instance (MASTER_SPEC §32.7).
        // A declaration naming the root, `..` or an absolute path is refused here, when the
        // package loads, rather than when a snapshot is first taken or restored.
        for game in &def.games {
            if let Some(scope) = &game.snapshot {
                scope
                    .validate()
                    .map_err(|error| GameRegistryError::InvalidSnapshotScope {
                        game_id: game.id.clone(),
                        reason: error.to_string(),
                    })?;
            }
        }

        // 5. Frameworks name defined games, and their detection paths can be checked
        for framework in &def.frameworks {
            if !new_game_ids.contains(&framework.game) {
                return Err(GameRegistryError::UndefinedGameInFramework {
                    framework_id: framework.id.clone(),
                    game_id: framework.game.clone(),
                });
            }
            if let Some(detection) = &framework.detection {
                if detection.marker.as_str().trim().is_empty() {
                    return Err(GameRegistryError::InvalidFrameworkDetection {
                        framework_id: framework.id.clone(),
                        reason: "its detection marker is empty".to_string(),
                    });
                }
                let mut seen = BTreeSet::new();
                for required in &detection.required {
                    let path = required.as_str();
                    if path.trim().is_empty() {
                        return Err(GameRegistryError::InvalidFrameworkDetection {
                            framework_id: framework.id.clone(),
                            reason: "a required file path is empty".to_string(),
                        });
                    }
                    if path.contains('*') {
                        return Err(GameRegistryError::InvalidFrameworkDetection {
                            framework_id: framework.id.clone(),
                            reason: format!(
                                "required file '{path}' is a glob; required files must be exact paths"
                            ),
                        });
                    }
                    if !seen.insert(fold_path_case(path)) {
                        return Err(GameRegistryError::InvalidFrameworkDetection {
                            framework_id: framework.id.clone(),
                            reason: format!("required file '{path}' is listed more than once"),
                        });
                    }
                }
            }
        }

        // 6. Tools name defined games and their Linux build recipes must be usable.
        for tool in &def.tools {
            if !new_game_ids.contains(&tool.game) {
                return Err(GameRegistryError::UndefinedGameInTool {
                    tool_id: tool.id.clone(),
                    game_id: tool.game.clone(),
                });
            }
            if let Some(build) = &tool.linux_build {
                validate_linux_build(build).map_err(|reason| {
                    GameRegistryError::InvalidLinuxToolBuild {
                        tool_id: tool.id.clone(),
                        reason,
                    }
                })?;
            }
        }

        // 7. Each load order must be able to work, or it would silently do nothing.
        for game in &def.games {
            let mut load_order_ids = BTreeSet::new();
            for rule in &game.load_orders {
                if rule.id.trim().is_empty() {
                    return Err(GameRegistryError::InvalidLoadOrder {
                        game_id: game.id.clone(),
                        reason: "a load order has an empty id".to_string(),
                    });
                }
                if !load_order_ids.insert(rule.id.clone()) {
                    return Err(GameRegistryError::InvalidLoadOrder {
                        game_id: game.id.clone(),
                        reason: format!("load order '{}' is declared twice", rule.id),
                    });
                }
                if rule.rules.kind == "creation_engine" {
                    return Err(GameRegistryError::InvalidLoadOrder {
                        game_id: game.id.clone(),
                        reason: format!(
                            "load order '{}' uses 'creation_engine', which moved into the \
                             agora.creation-engine plugin; declare it as a 'script' rule set \
                             and install that plugin",
                            rule.id
                        ),
                    });
                }
                if !matches!(rule.rules.kind.as_str(), "none" | "script") {
                    return Err(GameRegistryError::InvalidLoadOrder {
                        game_id: game.id.clone(),
                        reason: format!(
                            "load order '{}' has unknown rule kind '{}'",
                            rule.id, rule.rules.kind
                        ),
                    });
                }
                if let LoadOrderFormat::Lines { active_prefix, .. } = &rule.format {
                    if active_prefix.chars().any(char::is_whitespace) {
                        return Err(GameRegistryError::InvalidPluginList {
                            game_id: game.id.clone(),
                            reason: "active_prefix must not contain whitespace".to_string(),
                        });
                    }
                    let matches_user_file = game.user_files.iter().any(|uf| {
                        uf.instance_path == rule.file
                            && uf.strategy == UserFileStrategy::JournaledSwap
                    });
                    if rule.destination == agora_game_api::LoadOrderDestination::Instance
                        && !matches_user_file
                    {
                        return Err(GameRegistryError::PluginListUserFileNotFound {
                            game_id: game.id.clone(),
                            user_file: rule.file.clone(),
                        });
                    }
                    if rule.items.patterns.iter().all(|p| p.trim().is_empty()) {
                        return Err(GameRegistryError::InvalidPluginList {
                            game_id: game.id.clone(),
                            reason: "patterns names no item file".to_string(),
                        });
                    }
                }
                if rule
                    .rules
                    .entry
                    .as_deref()
                    .is_some_and(|entry| entry.trim().is_empty())
                {
                    return Err(GameRegistryError::InvalidLoadOrder {
                        game_id: game.id.clone(),
                        reason: format!("load order '{}' has an empty rule entrypoint", rule.id),
                    });
                }
                // A compiled package answers script hooks in Rust, and a script rule set may use
                // the package's `behaviours.load_order_rules` instead of its own `entry`. Whether
                // an owning plugin has an entrypoint is checked where the package is loaded.
                for name in &rule.rules.implicit {
                    if name.trim().is_empty() || name.contains(['/', '\\']) {
                        return Err(GameRegistryError::InvalidPluginList {
                            game_id: game.id.clone(),
                            reason: format!("implicit plugin '{name}' is not a plugin file name"),
                        });
                    }
                }
            }
        }

        // 7b. A save location must be a setting the game's own per-user file holds, for every store
        // it names, or an instance's save choice would write a file the game never reads.
        for game in &def.games {
            for rule in &game.save_location {
                let stores: Vec<StoreId> = if rule.stores.is_empty() {
                    game.stores.iter().map(|s| s.store.clone()).collect()
                } else {
                    rule.stores.clone()
                };
                for store in &stores {
                    let held = game
                        .user_files
                        .iter()
                        .any(|uf| uf.instance_path == rule.ini && uf.applies_to_store(store));
                    if !held {
                        return Err(GameRegistryError::SaveLocationUserFileNotFound {
                            game_id: game.id.clone(),
                            user_file: rule.ini.clone(),
                        });
                    }
                }
                if rule.section.trim().is_empty() || rule.key.trim().is_empty() {
                    return Err(GameRegistryError::InvalidSaveLocation {
                        game_id: game.id.clone(),
                        reason: "the section and key must be named".into(),
                    });
                }
                crate::game_saves::validate_own_template(
                    &rule.own_value,
                    &rule.relative_to,
                    &rule.shared_dir,
                )
                .and_then(|()| crate::game_saves::validate_recognition(rule.recognition.as_ref()))
                .map_err(|error| GameRegistryError::InvalidSaveLocation {
                    game_id: game.id.clone(),
                    reason: error.to_string(),
                })?;
            }
            for folder in &game.save_paths {
                let result = crate::game_saves::validate_folder_path(folder.path())
                    .and_then(|_| crate::game_saves::validate_recognition(folder.recognition()))
                    .and_then(|()| {
                        if let Some((value, base)) = folder.own_layout() {
                            crate::game_saves::validate_own_template(value, base, folder.path())?;
                        }
                        Ok(())
                    });
                result.map_err(|error| GameRegistryError::InvalidSaveLocation {
                    game_id: game.id.clone(),
                    reason: error.to_string(),
                })?;
            }
        }

        // 7c. An INI check must name a per-user file the game keeps, and it must actually say what
        // is wrong. A check that cannot fail is a mistake, not a pass.
        for game in &def.games {
            for check in &game.ini_checks {
                let reason = if check.file.trim().is_empty()
                    || check.section.trim().is_empty()
                    || check.key.trim().is_empty()
                {
                    Some("its file, section and key must be named".to_string())
                } else if !game
                    .user_files
                    .iter()
                    .any(|user_file| user_file.instance_path.as_str() == check.file)
                {
                    Some(format!(
                        "its file '{}' is not one of the game's user files",
                        check.file
                    ))
                } else if !check.has_condition() {
                    Some(format!(
                        "'{}' in [{}] names no condition to check",
                        check.key, check.section
                    ))
                } else if check.needs_default() && check.default.is_none() {
                    Some(format!(
                        "'{}' in [{}] needs the game's default value for a numeric check",
                        check.key, check.section
                    ))
                } else if check.message.trim().is_empty() {
                    Some("it has no message".to_string())
                } else if !check.source.starts_with("https://")
                    && !check.source.starts_with("http://")
                {
                    Some("its source must be a URL".to_string())
                } else {
                    check.at_least_from.as_ref().and_then(|from| {
                        if from.section.trim().is_empty() || from.key.trim().is_empty() {
                            Some("at_least_from must name a section and key".to_string())
                        } else {
                            None
                        }
                    })
                };
                if let Some(reason) = reason {
                    return Err(GameRegistryError::InvalidIniCheck {
                        game_id: game.id.clone(),
                        reason,
                    });
                }
            }
        }

        // 8. Launch alternatives must be well-formed and start a program inside the game
        for game in &def.games {
            let mut seen = BTreeSet::new();
            for alt in &game.launch_alternatives {
                let reason = if alt.id.trim().is_empty() {
                    Some("an alternative has an empty id".to_string())
                } else if !seen.insert(alt.id.clone()) {
                    Some(format!("alternative '{}' is declared twice", alt.id))
                } else if condition_names_no_path(&alt.when) {
                    Some(format!(
                        "alternative '{}' has an empty present path",
                        alt.id
                    ))
                } else if !matches!(
                    alt.executable,
                    GamePath::Runtime { .. } | GamePath::Base { .. } | GamePath::Install { .. }
                ) {
                    Some(format!(
                        "alternative '{}' must start a program inside the game's runtime, base or install folder",
                        alt.id
                    ))
                } else {
                    None
                };
                if let Some(reason) = reason {
                    return Err(GameRegistryError::InvalidLaunchAlternative {
                        game_id: game.id.clone(),
                        reason,
                    });
                }
            }
        }

        // Commit mutations only after all checks pass
        let pkg_idx = self.packages.len();
        for game in &def.games {
            self.games.insert(game.id.clone(), (pkg_idx, game.clone()));
        }
        for (key, game_id) in new_store_claims {
            self.store_products.insert(key, game_id);
        }
        self.packages.push((source, package));

        Ok(())
    }

    pub fn build(self) -> GameRegistry {
        GameRegistry {
            packages: self.packages,
            games: self.games,
            store_products: self.store_products,
            services: self.services,
        }
    }
}

impl GameRegistry {
    pub fn builder() -> GameRegistryBuilder {
        GameRegistryBuilder::default()
    }

    pub fn empty() -> Self {
        Self {
            packages: Vec::new(),
            games: BTreeMap::new(),
            store_products: HashMap::new(),
            services: Vec::new(),
        }
    }

    /// Whether any game is registered. Core runs without one, but an adapter
    /// that forgot to register would lose every game's catalogs and providers
    /// without an error, so startup says so.
    pub fn is_empty(&self) -> bool {
        self.games.is_empty()
    }

    /// Run every package's startup recovery, through
    /// [`crate::startup_recovery::run_at_startup`]. Returns the packages' report lines.
    pub fn recover_at_startup(&self, ctx: &crate::ctx::Ctx) -> Vec<String> {
        self.services
            .iter()
            .flat_map(|services| services.recover_at_startup(ctx))
            .collect()
    }

    /// Load every package's catalogs. All packages run even if one fails; the
    /// first error is returned after the others have had their turn.
    pub fn load_catalogs(
        &self,
        ctx: &Ctx,
        registry: Option<&rusqlite::Connection>,
        event: CatalogEvent,
    ) -> LauncherResult<Vec<String>> {
        let mut warnings = Vec::new();
        let mut first_error = None;
        for services in &self.services {
            match services.load_catalogs(ctx, registry, event) {
                Ok(mut more) => warnings.append(&mut more),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(warnings),
        }
    }

    /// Every compiled package's content providers, in registration order.
    pub fn builtin_providers(&self, ctx: &Ctx) -> Vec<Arc<dyn crate::providers::ContentProvider>> {
        self.services
            .iter()
            .flat_map(|services| services.providers(ctx))
            .collect()
    }

    /// Every package's instances behind one backend, or an error naming the
    /// missing setup when no package provides any.
    pub fn instance_backend(&self) -> LauncherResult<Arc<dyn InstanceBackend>> {
        let mut backends: Vec<_> = self
            .services
            .iter()
            .filter_map(|services| services.instances())
            .collect();
        // Generic game instances exist for every registered package, so
        // `instances.*` and `content.*` work for them through the same SDK
        // calls Minecraft's package uses (MASTER_SPEC §30.12). A registry with
        // no packages still says so: there is nothing to enumerate.
        if !self.packages.is_empty() {
            backends.push(Arc::new(crate::game_hooks::GenericInstanceBackend));
        }
        match backends.len() {
            0 => Err(LauncherError::Generic {
                code: "ERR_NO_GAME_PACKAGE".into(),
                message: "No game package is registered to handle instances.".into(),
            }),
            1 => Ok(backends.into_iter().next().expect("one backend")),
            _ => Ok(Arc::new(InstanceBackends(backends))),
        }
    }

    /// Iterator over registered game definitions, ordered by game id.
    pub fn games(&self) -> impl Iterator<Item = &GameDefinition> {
        self.games.values().map(|(_, def)| def)
    }

    pub fn game(&self, id: &GameId) -> Option<&GameDefinition> {
        self.games.get(id).map(|(_, def)| def)
    }

    pub fn package_for(&self, id: &GameId) -> Option<&Arc<dyn GamePackage>> {
        self.games.get(id).map(|(idx, _)| &self.packages[*idx].1)
    }

    /// The framework `framework_id` of `game`, as the game's package declares it (MASTER_SPEC §26.6).
    pub fn framework(
        &self,
        game: &GameId,
        framework_id: &FrameworkId,
    ) -> Option<&agora_game_api::FrameworkDefinition> {
        self.package_for(game)?
            .definition()
            .frameworks
            .iter()
            .find(|framework| framework.game == *game && framework.id == *framework_id)
    }

    /// Every framework the game declares, as its package lists them.
    pub fn frameworks_for(&self, game: &GameId) -> Vec<&agora_game_api::FrameworkDefinition> {
        self.package_for(game)
            .map(|package| {
                package
                    .definition()
                    .frameworks
                    .iter()
                    .filter(|framework| framework.game == *game)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The tool `tool_id` of `game`, as the game's package declares it (MASTER_SPEC §26.9).
    pub fn tool(&self, game: &GameId, tool_id: &ToolId) -> Option<&agora_game_api::ToolDefinition> {
        self.package_for(game)?
            .definition()
            .tools
            .iter()
            .find(|tool| tool.game == *game && tool.id == *tool_id)
    }

    pub fn source_for(&self, id: &GameId) -> Option<&PackageSource> {
        self.games.get(id).map(|(idx, _)| &self.packages[*idx].0)
    }

    pub fn game_for_store_product(&self, store: &StoreId, product: &str) -> Option<&GameId> {
        self.store_products
            .get(&(store.clone(), product.to_string()))
    }

    /// The games whose executable (a version source a game declares) is inside `folder`. A folder
    /// the user added is identified by this: a game is in it when its executable is there.
    pub fn games_with_executable_in(&self, folder: &Path) -> Vec<GameId> {
        self.games()
            .filter(|game| {
                game.version_sources.iter().any(|source| {
                    matches!(
                        source,
                        agora_game_api::VersionSource::Executable { path }
                            if folder.join(path.as_str()).is_file()
                    )
                })
            })
            .map(|game| game.id.clone())
            .collect()
    }

    /// The one game a folder holds. Two games matching the same folder is no answer at all, so
    /// the folder stays unidentified rather than guessing.
    pub fn game_for_folder(&self, folder: &Path) -> Option<GameId> {
        match self.games_with_executable_in(folder).as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Runtime matching and install identification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameInventory {
    pub installs: Vec<IdentifiedInstall>,
    pub unsupported: Vec<DiscoveredInstall>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentifiedInstall {
    pub game: GameId,
    pub install_id: InstallId,
    pub discovered: DiscoveredInstall,
    pub add_ons: Vec<DiscoveredInstall>,
    pub runtime: RuntimeResolution,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RuntimeResolution {
    Identified {
        runtime: RuntimeIdentity,
        source: String,
    },
    Unidentified {
        reasons: Vec<String>,
    },
}

pub(crate) const PLAYER_VERSION_SOURCE: &str = "player";

#[derive(Debug, thiserror::Error)]
pub enum PlayerVersionError {
    #[error("game version must have the form X.Y.Z.W with four numbers from 0 to 65535")]
    Invalid,
    #[error("stated game version {stated} disagrees with detected version {detected}")]
    Mismatch { stated: String, detected: String },
}

impl IdentifiedInstall {
    /// Apply a player-stated version to a copy of this install for instance creation.
    /// A mismatch with a detected version requires explicit consent.
    pub fn with_player_version(
        &self,
        version: &str,
        allow_mismatch: bool,
    ) -> Result<Self, PlayerVersionError> {
        let stated = parse_player_version(version).ok_or(PlayerVersionError::Invalid)?;
        let mut runtime = match &self.runtime {
            RuntimeResolution::Identified { runtime, .. } => {
                if !allow_mismatch && parse_player_version(&runtime.version) != Some(stated) {
                    return Err(PlayerVersionError::Mismatch {
                        stated: version.to_string(),
                        detected: runtime.version.clone(),
                    });
                }
                runtime.clone()
            }
            RuntimeResolution::Unidentified { .. } => RuntimeIdentity {
                game: self.game.clone(),
                store: self.discovered.store.clone(),
                version: String::new(),
                build: self.discovered.store_build.clone(),
            },
        };
        runtime.version = version.to_string();
        Ok(Self {
            runtime: RuntimeResolution::Identified {
                runtime,
                source: PLAYER_VERSION_SOURCE.to_string(),
            },
            ..self.clone()
        })
    }

    pub fn game_install(&self) -> Option<GameInstall> {
        match &self.runtime {
            RuntimeResolution::Identified { runtime, .. } => Some(GameInstall {
                id: self.install_id.clone(),
                runtime: runtime.clone(),
                kind: self.discovered.kind.clone(),
                location: self.discovered.location.to_string_lossy().to_string(),
                volume: self.discovered.volume.clone(),
                capabilities: self.discovered.capabilities.clone(),
            }),
            RuntimeResolution::Unidentified { .. } => None,
        }
    }
}

fn parse_player_version(version: &str) -> Option<[u16; 4]> {
    let mut parts = version.split('.');
    let mut numbers = [0; 4];
    for number in &mut numbers {
        let part = parts.next()?;
        if part.len() > 5 || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

/// `{store}:{product}`, stable across runs, because bases and instances refer
/// to installs by it. A product that is not already a valid id part is
/// lowercased and sanitised, then suffixed with a hash of the original, so two
/// products that sanitise alike (`A.B` and `a-b`) still get different ids.
pub fn make_install_id(store: &StoreId, product: &str) -> InstallId {
    let mut part = String::new();
    for c in product.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
            part.push(c);
        } else if !part.ends_with('-') {
            part.push('-');
        }
    }
    let part = part.trim_matches(|c| c == '-' || c == '_');
    let budget = agora_game_api::MAX_ID_LEN.saturating_sub(store.as_str().len() + 1);
    let id = if !part.is_empty() && part == product && part.len() <= budget {
        part.to_string()
    } else {
        let suffix = format!("{:08x}", fnv1a_32(product));
        let keep = budget.saturating_sub(suffix.len() + 1);
        let prefix = part[..part.len().min(keep)].trim_end_matches(['-', '_']);
        if prefix.is_empty() {
            suffix
        } else {
            format!("{prefix}-{suffix}")
        }
    };
    InstallId::new(format!("{}:{id}", store.as_str()))
        .expect("store ids are short and the product part is sanitised")
}

pub fn fnv1a_32(s: &str) -> u32 {
    let mut hash = 0x811c9dc5u32;
    for byte in s.as_bytes() {
        hash ^= *byte as u32;
        hash = hash.wrapping_mul(0x01000193);
    }
    hash
}

/// What is installed on this machine: the stores' installs and the folders the user added by hand
/// (MASTER_SPEC §26.3), identified against the registry. Every adapter asks this one function, so a
/// custom-folder game appears in the Installs list, the instance and base dialogs, import and the
/// CLI alike.
pub fn installed_games(ctx: &Ctx) -> GameInventory {
    let report = crate::game_discovery::discover_with_folders(&ctx.paths);
    identify_installs(
        &ctx.games,
        &report,
        &crate::game_discovery::file_version::read_file_version,
    )
}

pub fn identify_installs(
    registry: &GameRegistry,
    report: &DiscoveryReport,
    read_version: &dyn Fn(&Path) -> Option<String>,
) -> GameInventory {
    let mut installs = Vec::new();
    let mut unsupported = Vec::new();

    let base_games: Vec<&DiscoveredInstall> = report
        .installs
        .iter()
        .filter(|i| i.kind == InstallKind::BaseGame)
        .collect();

    for bg in base_games {
        // A folder the user added has no store product, so it is matched by its executable.
        let claimed = if bg.store == agora_game_api::StoreId::direct() {
            registry.game_for_folder(&bg.location)
        } else {
            registry
                .game_for_store_product(&bg.store, &bg.product)
                .cloned()
        };
        if let Some(game_id) = claimed {
            let game_def = registry
                .game(&game_id)
                .expect("game definition must exist for claimed product");

            let add_ons: Vec<DiscoveredInstall> = report
                .installs
                .iter()
                .filter(|i| {
                    i.kind == InstallKind::AddOn
                        && i.store == bg.store
                        && i.parent_product.as_deref() == Some(&bg.product)
                })
                .cloned()
                .collect();

            let install_id = make_install_id(&bg.store, &bg.product);
            let runtime =
                resolve_runtime(game_def, bg, read_version, registry.package_for(&game_id));

            installs.push(IdentifiedInstall {
                game: game_id,
                install_id,
                discovered: bg.clone(),
                add_ons,
                runtime,
            });
        } else {
            unsupported.push(bg.clone());
        }
    }

    GameInventory {
        installs,
        unsupported,
    }
}

/// Drive a hook future to completion. The hooks themselves only wait on the
/// plugin thread's synchronous bridge, so parking this thread is enough and no
/// Tokio runtime is created here.
pub(crate) fn block_on_hook<T>(future: impl std::future::Future<Output = T>) -> T {
    use std::task::{Context, Poll, Wake, Waker};
    struct ThreadWaker(std::thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}

fn resolve_runtime(
    game_def: &GameDefinition,
    discovered: &DiscoveredInstall,
    read_version: &dyn Fn(&Path) -> Option<String>,
    package: Option<&Arc<dyn GamePackage>>,
) -> RuntimeResolution {
    let mut reasons = Vec::new();

    for source in &game_def.version_sources {
        match source {
            agora_game_api::VersionSource::Executable { path } => {
                if !discovered.capabilities.executables_readable {
                    reasons.push("executables not readable".to_string());
                    continue;
                }
                let path_str = path.as_str();
                if path_str.is_empty()
                    || RelPath::new(path_str).is_err()
                    || path_str.split('/').any(|p| p == "..")
                    || path_str.split('\\').any(|p| p == "..")
                {
                    reasons.push(format!("executable path {path_str} escapes install"));
                    continue;
                }
                let relative = std::path::Path::new(path_str);
                if relative.is_absolute() {
                    reasons.push(format!("executable path {path_str} is absolute"));
                    continue;
                }
                let exe_path = discovered.location.join(relative);
                match read_version(&exe_path) {
                    Some(version) => {
                        return RuntimeResolution::Identified {
                            runtime: RuntimeIdentity {
                                game: game_def.id.clone(),
                                store: discovered.store.clone(),
                                version,
                                build: discovered.store_build.clone(),
                            },
                            source: "executable".to_string(),
                        };
                    }
                    None => {
                        reasons.push(format!("could not read executable version from {path_str}"));
                    }
                }
            }
            agora_game_api::VersionSource::StoreRecord => {
                let version = discovered
                    .store_version
                    .clone()
                    .or_else(|| discovered.store_build.clone());
                match version {
                    Some(version) => {
                        return RuntimeResolution::Identified {
                            runtime: RuntimeIdentity {
                                game: game_def.id.clone(),
                                store: discovered.store.clone(),
                                version,
                                build: discovered.store_build.clone(),
                            },
                            source: "store_record".to_string(),
                        };
                    }
                    None => {
                        reasons.push("store record missing version and build".to_string());
                    }
                }
            }
            agora_game_api::VersionSource::PackageBehaviour => {
                let Some(package) = package else {
                    reasons.push("the game's package is not registered".to_string());
                    continue;
                };
                let runtime = RuntimeIdentity {
                    game: game_def.id.clone(),
                    store: discovered.store.clone(),
                    version: discovered
                        .store_version
                        .clone()
                        .or_else(|| discovered.store_build.clone())
                        .unwrap_or_default(),
                    build: discovered.store_build.clone(),
                };
                let install = GameInstall {
                    id: make_install_id(&discovered.store, &discovered.product),
                    runtime: runtime.clone(),
                    kind: discovered.kind.clone(),
                    location: discovered.location.to_string_lossy().to_string(),
                    volume: discovered.volume.clone(),
                    capabilities: discovered.capabilities.clone(),
                };
                match block_on_hook(package.detect_runtime(install)) {
                    Ok(Some(identity)) => {
                        return RuntimeResolution::Identified {
                            runtime: identity,
                            source: "package_behaviour".to_string(),
                        };
                    }
                    Ok(None) => {
                        reasons.push("the package's detect_runtime found no version".to_string());
                    }
                    Err(error) => reasons.push(format!(
                        "the package's detect_runtime failed: {}",
                        error.message
                    )),
                }
            }
        }
    }

    RuntimeResolution::Unidentified { reasons }
}

#[cfg(test)]
#[test]
fn game_registry_resolves_runtime_from_pe_without_windows_api() {
    let dir = tempfile::tempdir().unwrap();
    let package = test_support::package("pe-game");
    let mut definition = package.definition().games[0].clone();
    definition.version_sources = vec![agora_game_api::VersionSource::Executable {
        path: RelPath::new("game.exe").unwrap(),
    }];
    std::fs::write(
        dir.path().join("game.exe"),
        crate::pe_version::fixture::synthetic_pe(0x20b, [1, 6, 1170, 0]),
    )
    .unwrap();
    let discovered = DiscoveredInstall {
        store: StoreId::direct(),
        product: "fixture".into(),
        name: "PE Game".into(),
        kind: InstallKind::BaseGame,
        parent_product: None,
        location: dir.path().to_path_buf(),
        store_version: None,
        store_build: None,
        executables: vec!["game.exe".into()],
        capabilities: agora_game_api::InstallCapabilities {
            executables_readable: true,
            accepts_new_files: true,
            relocatable: true,
        },
        volume: None,
    };

    assert_eq!(
        resolve_runtime(
            &definition,
            &discovered,
            &crate::game_discovery::file_version::read_file_version_from_pe,
            None,
        ),
        RuntimeResolution::Identified {
            runtime: RuntimeIdentity {
                game: definition.id,
                store: discovered.store,
                version: "1.6.1170.0".into(),
                build: None,
            },
            source: "executable".into(),
        }
    );
}

/// A minimal package for tests that need a registered game but not its data.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use agora_game_api::{
        DeploymentStrategy, GameDefinition, GameId, GamePackage, PackageDefinition,
    };
    use std::sync::Arc;

    struct Package(PackageDefinition);

    impl GamePackage for Package {
        fn definition(&self) -> &PackageDefinition {
            &self.0
        }
    }

    /// A package defining one game, `game_id`, with no stores and no data.
    pub fn package(game_id: &str) -> Arc<dyn GamePackage> {
        Arc::new(Package(PackageDefinition {
            id: format!("test.{game_id}"),
            version: semver::Version::new(0, 1, 0),
            api_range: semver::VersionReq::parse(">=0.1, <0.2").expect("valid range"),
            parents: Vec::new(),
            game_templates: std::collections::BTreeMap::new(),
            behaviours: None,
            games: vec![GameDefinition {
                long_path_aware: false,
                snapshot: None,
                mo2_game_name: None,
                import_ids: Default::default(),
                session: Default::default(),
                id: GameId::new(game_id).expect("valid game id"),
                extends: None,
                name: game_id.to_string(),
                stores: Vec::new(),
                version_sources: Vec::new(),
                deployment: DeploymentStrategy::Redirect,
                content_rules: Vec::new(),
                framework_ids: Vec::new(),
                tool_ids: Vec::new(),
                launch: None,
                user_files: Vec::new(),
                save_paths: Vec::new(),
                linked_archive_patterns: Vec::new(),
                declared_writes: Vec::new(),
                excluded_paths: Vec::new(),
                content_layout: None,
                load_orders: Vec::new(),
                runtime_files: Vec::new(),
                save_location: Vec::new(),
                ini_checks: Vec::new(),
                launch_alternatives: Vec::new(),
                copy_patterns: Vec::new(),
            }],
            frameworks: Vec::new(),
            tools: Vec::new(),
        }))
    }
}

#[cfg(test)]
mod framework_detection_tests {
    use super::*;
    use agora_game_api::{
        FrameworkDefinition, FrameworkDetection, FrameworkVersionSource, GamePackage,
        PackageDefinition,
    };
    use std::sync::Arc;

    struct Package(PackageDefinition);

    impl GamePackage for Package {
        fn definition(&self) -> &PackageDefinition {
            &self.0
        }
    }

    fn package_with_required(required: &[&str]) -> Arc<dyn GamePackage> {
        let base = test_support::package("detection-game");
        let mut definition = base.definition().clone();
        definition.frameworks = vec![FrameworkDefinition {
            id: FrameworkId::new("skse").unwrap(),
            game: GameId::new("detection-game").unwrap(),
            name: "Script extender".into(),
            version: "1.0".into(),
            supported_runtimes: Vec::new(),
            required_frameworks: Vec::new(),
            content: Vec::new(),
            launch: None,
            detection: Some(FrameworkDetection {
                marker: RelPath::new("loader.exe").unwrap(),
                required: required
                    .iter()
                    .map(|path| RelPath::new(*path).unwrap())
                    .collect(),
                version: Some(FrameworkVersionSource::PeFileVersion),
            }),
        }];
        Arc::new(Package(definition))
    }

    #[test]
    fn required_framework_files_must_be_exact_non_empty_and_unique() {
        for (required, expected) in [
            (vec!["Data/*.pex"], "glob"),
            (vec!["Data/SKSE.pex", "data/skse.PEX"], "more than once"),
            (vec![""], "empty"),
        ] {
            let mut builder = GameRegistry::builder();
            let error = builder
                .add(
                    PackageSource::Compiled {
                        crate_name: "test".into(),
                    },
                    package_with_required(&required),
                )
                .unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "{required:?}: {error}"
            );
        }

        let mut builder = GameRegistry::builder();
        builder
            .add(
                PackageSource::Compiled {
                    crate_name: "test".into(),
                },
                package_with_required(&["Data/Scripts/SKSE.pex"]),
            )
            .unwrap();
    }
}
