pub mod custom_folders;
pub mod epic;
pub mod file_version;
pub mod gog;
pub mod microsoft_store;
pub mod platform;
pub mod steam;
pub mod volume;

use std::path::PathBuf;

use agora_game_api::InstallId;
pub use agora_game_api::{InstallCapabilities, InstallKind, StoreId, VolumeInfo};
use serde::{Deserialize, Serialize};

use self::epic::EpicAdapter;
use self::gog::GogAdapter;
use self::microsoft_store::MicrosoftStoreAdapter;
use self::steam::SteamAdapter;
use self::volume::VolumeDetector;
use crate::app_paths::AppPaths;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredInstall {
    pub store: StoreId,
    pub product: String, // Steam app id, GOG game id, Epic AppName, MS Store Identity Name
    pub name: String,
    pub kind: InstallKind,
    pub parent_product: Option<String>, // for add-ons: the base game's `product` in the same store
    pub location: PathBuf,
    pub store_version: Option<String>,
    pub store_build: Option<String>,
    pub executables: Vec<String>, // launch executables the store declares, relative to location, game before launcher
    pub capabilities: InstallCapabilities,
    pub volume: Option<VolumeInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryWarning {
    pub store: StoreId,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryReport {
    pub installs: Vec<DiscoveredInstall>,
    pub warnings: Vec<DiscoveryWarning>,
}

impl DiscoveryReport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn combine(&mut self, mut other: DiscoveryReport) {
        self.installs.append(&mut other.installs);
        self.warnings.append(&mut other.warnings);
    }

    /// Resolve saved install IDs, including a hand-added folder hidden by its Steam listing.
    pub fn install_for_id(&self, paths: &AppPaths, id: &InstallId) -> Option<DiscoveredInstall> {
        let matches = |install: &DiscoveredInstall| {
            crate::game_registry::make_install_id(&install.store, &install.product) == *id
        };
        self.installs
            .iter()
            .find(|install| matches(install))
            .cloned()
            .or_else(|| {
                if !id.as_str().starts_with("direct:") {
                    return None;
                }
                custom_folders::discover_folders(paths)
                    .0
                    .into_iter()
                    .find(matches)
            })
    }
}

pub trait StoreAdapter: Send + Sync {
    fn store_id(&self) -> StoreId;
    fn discover(&self, volume_detector: &VolumeDetector) -> DiscoveryReport;
}

/// Discover all game installs and add-ons across all supported stores, then the game folders the
/// user added by hand (MASTER_SPEC §26.3). Discovery and identification use this so a custom
/// folder is found the same way everywhere.
pub fn discover_with_folders(paths: &AppPaths) -> DiscoveryReport {
    let mut report = discover_stores(paths);
    let (installs, warnings) = custom_folders::discover_folders(paths);
    let steam = StoreId::steam();
    let direct = installs
        .into_iter()
        .filter(|folder| {
            !report.installs.iter().any(|install| {
                install.store == steam
                    && steam::roots::same_directory(&install.location, &folder.location)
            })
        })
        .collect::<Vec<_>>();
    report.installs.extend(direct);
    report.warnings.extend(warnings);
    report
}

/// Discover all game installs and add-ons across all supported stores.
pub fn discover_all() -> DiscoveryReport {
    discover_from_roots(platform::find_steam_roots())
}

fn discover_stores(paths: &AppPaths) -> DiscoveryReport {
    match steam::roots::active(paths) {
        Ok(roots) => discover_from_roots(roots),
        Err(error) => {
            let mut report = discover_all();
            report.warnings.push(DiscoveryWarning {
                store: StoreId::steam(),
                message: error.to_string(),
            });
            report
        }
    }
}

fn discover_from_roots(roots: Vec<PathBuf>) -> DiscoveryReport {
    let detector = VolumeDetector::new();
    let mut report = DiscoveryReport::new();

    report.combine(SteamAdapter::discover_roots(&roots, &detector));
    report.combine(GogAdapter::discover_system(&detector));
    report.combine(EpicAdapter::discover_system(&detector));
    report.combine(MicrosoftStoreAdapter::discover_system(&detector));

    report
}
