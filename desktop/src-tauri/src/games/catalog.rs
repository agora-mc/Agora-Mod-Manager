//! The curated catalog for games other than Minecraft (`agora games catalog`, MASTER_SPEC §26.8).
//! Owned by the `catalog` slice. A thin adapter over agora-core's registry and `catalog_install`,
//! the same services the CLI calls, so both show the same hash outcome and the same refusals.

use agora_core::artifact_hash::HashOrigin;
use agora_core::catalog_install::{
    self, CatalogPlan, FrameworkCheck, FrameworkProblem, HashReport, HttpTransport, InstallReport,
    InstallRequest, InstallState, PlannedSource, UnmetFramework,
};
use agora_core::download_watch::{self, ManualDownloadLook};
use agora_core::game_registry::GameRegistry;
use agora_core::github_release::GitHubAuth;
use agora_core::registry::{GameCatalogItem, GameCompatibility, RegistryService};
use agora_game_api::{FrameworkId, GameId};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

use super::error::{GamesError, CORE_FAILED, TASK_FAILED};

/// The game id Minecraft's catalog is browsed under, which is not this catalog.
const MINECRAFT: &str = "minecraft";
/// The request named a game this catalog does not serve.
const BAD_GAME: &str = "bad_game";
/// No catalog entry has the id the request named.
const NO_ENTRY: &str = "no_entry";

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

/// The curated entries for one game, and the instances an entry can be installed into.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogListing {
    pub entries: Vec<CatalogEntryDto>,
    pub instances: Vec<InstanceChoiceDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogEntryDto {
    pub id: String,
    pub name: String,
    pub author: Option<String>,
    pub description: Option<String>,
    /// `github_release`, `direct_hash` or `manual_link`: where the file comes from.
    pub download_strategy: String,
    pub status: String,
    /// The page the player opens. For a `manual_link` entry this is its
    /// source URL even when the manifest left `page_url` out.
    pub page_url: Option<String>,
    pub compatibility: Vec<CompatibilityDto>,
    /// `mod` today; the manifest's `content_type`.
    pub content_type: String,
    /// Published vote counts from the signed registry build (0 when the registry
    /// predates them).
    pub upvotes: i64,
    pub downvotes: i64,
    pub net_score: i64,
    /// Curator-protected: takes no votes.
    pub is_immune: bool,
    /// The GitHub issue votes are cast on, or `None` when the entry has none yet.
    pub vote_issue_number: Option<i64>,
    /// The curator's note, shown on the mod page.
    pub curator_note: Option<String>,
    /// Base (curator-vetted) categories first, then community ones.
    pub categories: Vec<CatalogCategoryDto>,
    /// When the entry was added to the catalog, if known.
    pub date_added: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogCategoryDto {
    /// A slug such as `ui-tweaks`.
    pub id: String,
    /// A community (unvetted) category rather than a curator's base one.
    pub community: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatibilityDto {
    pub stores: Vec<String>,
    pub game_versions: Vec<String>,
    pub requires: Vec<RequirementDto>,
    /// The release asset this entry picks, or the file-name pattern a
    /// manual download must match.
    pub asset: Option<String>,
    /// One short line shown with a manual download, such as which file to pick.
    pub download_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequirementDto {
    pub framework: String,
    /// The game's name for it, or the id when the game does not declare it.
    pub name: String,
    pub min_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceChoiceDto {
    pub instance_id: String,
    pub name: String,
}

impl CatalogEntryDto {
    fn new(games: &GameRegistry, item: &GameCatalogItem) -> Self {
        Self {
            id: item.id.clone(),
            name: item.name.clone(),
            author: item.author.clone(),
            description: item.description.clone(),
            download_strategy: item.download_strategy.clone(),
            status: item.status.clone(),
            page_url: item.page_url.clone().or_else(|| {
                (item.download_strategy == "manual_link").then(|| item.source_identifier.clone())
            }),
            compatibility: item
                .game_compatibility
                .iter()
                .map(|compat| CompatibilityDto::new(games, &item.game, compat))
                .collect(),
            content_type: item.content_type.clone(),
            upvotes: item.upvotes,
            downvotes: item.downvotes,
            net_score: item.net_score,
            is_immune: item.is_immune,
            vote_issue_number: item.vote_issue_number,
            curator_note: item.curator_note.clone(),
            categories: item
                .categories
                .iter()
                .map(|category| CatalogCategoryDto {
                    id: category.id.clone(),
                    community: category.community,
                })
                .collect(),
            date_added: item.date_added.clone(),
        }
    }
}

impl CompatibilityDto {
    fn new(games: &GameRegistry, game: &str, compat: &GameCompatibility) -> Self {
        Self {
            stores: compat.stores.clone(),
            game_versions: compat.game_versions.clone(),
            requires: compat
                .requires
                .iter()
                .map(|r| RequirementDto {
                    framework: r.framework.clone(),
                    name: framework_name(games, game, &r.framework),
                    min_version: r.min_version.clone(),
                })
                .collect(),
            asset: compat.asset.clone(),
            download_hint: compat.download_hint.clone(),
        }
    }
}

/// The game's name for a framework, or the id as the entry wrote it when the game does not declare
/// it. The same name the install's warning uses.
fn framework_name(games: &GameRegistry, game: &str, framework: &str) -> String {
    GameId::new(game)
        .ok()
        .zip(FrameworkId::new(framework).ok())
        .and_then(|(game, id)| games.framework(&game, &id).map(|f| f.name.clone()))
        .unwrap_or_else(|| framework.to_string())
}

/// The curated entries for one game, with the game's instances to install them into. Errors
/// (a bad game, an unreadable registry) are errors, never an empty list.
#[tauri::command]
pub async fn games_catalog_list(
    app: tauri::AppHandle,
    game_id: String,
) -> Result<CatalogListing, GamesError> {
    tokio::task::spawn_blocking(move || -> Result<CatalogListing, GamesError> {
        let ctx = crate::core_context(&app)?;
        let game = known_game(&ctx.games, &game_id)?;
        let svc = RegistryService::new(ctx.clone());
        let items = svc.list_game_items(&game)?;
        let instances = agora_core::game_instance::list(&ctx)
            .map_err(core_failed)?
            .into_iter()
            .filter(|record| record.game.as_str() == game)
            .map(|record| InstanceChoiceDto {
                instance_id: record.instance_id,
                name: record.name,
            })
            .collect();
        Ok(CatalogListing {
            entries: items
                .iter()
                .map(|item| CatalogEntryDto::new(&ctx.games, item))
                .collect(),
            instances,
        })
    })
    .await
    .map_err(|_| GamesError::new(TASK_FAILED, "Reading the catalog did not finish."))?
}

// ---------------------------------------------------------------------------
// Installing
// ---------------------------------------------------------------------------

/// One install of a catalog entry into an instance.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogInstallRequest {
    pub game_id: String,
    pub instance_id: String,
    pub entry_id: String,
    /// Accept a file that differs from a curator pin or an earlier install. Never accepts a
    /// published hash that differs, and never overrides a framework refusal.
    pub install_anyway: bool,
    /// Install despite a store or game version mismatch, as the user chose.
    #[serde(default)]
    pub ignore_compatibility: bool,
    /// Install although a required framework is unmet, as the user chose.
    pub allow_missing_frameworks: bool,
    /// Plan only: nothing is downloaded or stored. An unmet framework is named, not refused.
    pub dry_run: bool,
    /// The file the player chose for a `manual_link` entry, or `None`.
    #[serde(default)]
    pub file_path: Option<String>,
    /// The player has seen the "no checksum" notice and chose to install anyway.
    #[serde(default)]
    pub confirm_no_checksum: bool,
}

/// What the install did, as a tagged reply the screen can read without parsing words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CatalogInstallReply {
    DryRun(PlanDto),
    AlreadyInstalled(AlreadyInstalledDto),
    Placed(PlacedDto),
    NeedsInstaller(NeedsInstallerDto),
    ManualDownload(ManualDownloadDto),
    WrongFileName(WrongFileNameDto),
    NeedsChecksum(NeedsChecksumDto),
}

/// The plan: the file that would be fetched, and the checks made before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanDto {
    pub item_id: String,
    pub item_name: String,
    pub instance_id: String,
    /// Where the file comes from, as a person reads it.
    pub source: String,
    pub file_name: String,
    /// The release tag, for a GitHub file.
    pub release: Option<String>,
    pub size: Option<u64>,
    pub frameworks: Vec<FrameworkDto>,
    /// The required frameworks that are not met. Only a dry run or a chosen override gets this far.
    pub unmet_frameworks: Vec<UnmetFrameworkDto>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameworkDto {
    pub framework: String,
    pub name: String,
    pub min_version: Option<String>,
    /// `None` when the framework is present but its version cannot be read.
    pub found_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnmetFrameworkDto {
    pub framework: String,
    pub name: String,
    pub min_version: Option<String>,
    /// `absent`, `too_old`, `undetectable` or `undeclared`.
    pub problem: &'static str,
    /// The version found, when it is `too_old`.
    pub found_version: Option<String>,
    /// The warning to show, as core words it.
    pub message: String,
    /// The catalog entry that provides it, when there is one.
    pub catalog_entry: Option<CatalogEntryRefDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogEntryRefDto {
    pub id: String,
    pub name: String,
}

/// The hash outcome in words the screen can show: whether a source or a curator checked the file,
/// how, and whether a differing expectation was accepted on purpose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HashDto {
    pub sha256: String,
    pub verified: bool,
    pub basis: String,
    /// Set when a differing expectation was accepted with `install_anyway`.
    pub confirmed_past: Option<HashOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlreadyInstalledDto {
    #[serde(flatten)]
    pub plan: PlanDto,
    pub installed_release: Option<String>,
    /// Whether the release the instance has is the one this entry would install.
    pub same_release: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlacedDto {
    #[serde(flatten)]
    pub plan: PlanDto,
    pub content_item_id: String,
    pub mount_path: String,
    /// The stored archive's size. Named apart from the plan's download `size`: both are flattened
    /// into one JSON object, and a repeated key would silently replace the plan's value.
    pub stored_size: u64,
    pub hash: HashDto,
}

/// The archive has an installer that asks questions. It is in the content store, not yet in the
/// instance: the screen opens the FOMOD wizard for `content_item_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NeedsInstallerDto {
    #[serde(flatten)]
    pub plan: PlanDto,
    pub content_item_id: String,
    /// The stored archive's size (see `PlacedDto::stored_size`).
    pub stored_size: u64,
    pub hash: HashDto,
    pub reason: String,
    pub top_level: Vec<String>,
}

/// A `manual_link` entry that needs the player's file. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualDownloadDto {
    pub item_id: String,
    pub item_name: String,
    pub page_url: String,
    /// The file-name pattern the chosen file must match.
    pub asset: String,
    pub hint: Option<String>,
}

/// The chosen file's name does not match the entry's pattern. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WrongFileNameDto {
    pub item_id: String,
    pub item_name: String,
    pub page_url: String,
    pub asset: String,
    pub file_name: String,
    pub hint: Option<String>,
}

/// The page publishes no checksum Agora can read. Nothing changed until the player confirms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NeedsChecksumDto {
    pub item_id: String,
    pub item_name: String,
    pub page_url: String,
    pub asset: String,
    pub file_name: String,
    pub hint: Option<String>,
}

/// Plan, and unless it is a dry run or already installed, fetch, check, store and place the entry.
/// The download is the slow part; the screen shows a working state until it returns.
#[tauri::command]
pub async fn games_catalog_install(
    app: tauri::AppHandle,
    request: CatalogInstallRequest,
) -> Result<CatalogInstallReply, GamesError> {
    tokio::task::spawn_blocking(move || -> Result<CatalogInstallReply, GamesError> {
        let ctx = crate::core_context(&app)?;
        let game = known_game(&ctx.games, &request.game_id)?;
        let svc = RegistryService::new(ctx.clone());
        let item = svc
            .get_game_item_for_install(&request.entry_id)?
            .ok_or_else(|| {
            GamesError::new(
                NO_ENTRY,
                format!(
                    "There is no catalog entry '{}'. Reload the Library to see the entries for this game.",
                    request.entry_id
                ),
            )
        })?;
        if item.game != game {
            return Err(GamesError::new(
                BAD_GAME,
                format!("'{}' is an entry for {}, not {game}.", item.id, item.game),
            ));
        }
        let transport = HttpTransport {
            clients: &ctx.http_clients,
            auth: GitHubAuth::default(),
        };
        let file = request.file_path.as_deref().map(std::path::Path::new);
        let core_request = InstallRequest {
            instance_id: &request.instance_id,
            item: &item,
            install_anyway: request.install_anyway,
            ignore_compatibility: request.ignore_compatibility,
            allow_missing_frameworks: request.allow_missing_frameworks,
            dry_run: request.dry_run,
            file,
            confirm_no_checksum: request.confirm_no_checksum,
        };
        // The install is async (it may download). It runs to completion on this blocking thread
        // through the runtime's handle: its future borrows a non-`Send` callback, which a command
        // future may not hold across an await.
        let report = tokio::runtime::Handle::current()
            .block_on(catalog_install::install(
                &ctx,
                &transport,
                core_request,
                &mut |_: &CatalogPlan| {},
            ))
            .map_err(GamesError::from)?;
        Ok(CatalogInstallReply::from(&report))
    })
    .await
    .map_err(|_| GamesError::new(TASK_FAILED, "Installing the catalog entry did not finish."))?
}

impl From<&InstallReport> for CatalogInstallReply {
    fn from(report: &InstallReport) -> Self {
        let plan = PlanDto::from(&report.plan);
        match &report.state {
            InstallState::DryRun => CatalogInstallReply::DryRun(plan),
            InstallState::AlreadyInstalled {
                installed_release,
                same_release,
            } => CatalogInstallReply::AlreadyInstalled(AlreadyInstalledDto {
                plan,
                installed_release: installed_release.clone(),
                same_release: *same_release,
            }),
            InstallState::Placed {
                content_item_id,
                mount_path,
                size,
                hash,
                ..
            } => CatalogInstallReply::Placed(PlacedDto {
                plan,
                content_item_id: content_item_id.clone(),
                mount_path: mount_path.clone(),
                stored_size: *size,
                hash: HashDto::from(hash),
            }),
            InstallState::NeedsInstaller {
                content_item_id,
                size,
                hash,
                reason,
                top_level,
                ..
            } => CatalogInstallReply::NeedsInstaller(NeedsInstallerDto {
                plan,
                content_item_id: content_item_id.clone(),
                stored_size: *size,
                hash: HashDto::from(hash),
                reason: reason.clone(),
                top_level: top_level.clone(),
            }),
            InstallState::ManualDownload {
                page_url,
                asset,
                hint,
            } => CatalogInstallReply::ManualDownload(ManualDownloadDto {
                item_id: report.plan.item_id.clone(),
                item_name: report.plan.item_name.clone(),
                page_url: page_url.clone(),
                asset: asset.clone(),
                hint: hint.clone(),
            }),
            InstallState::WrongFileName {
                page_url,
                asset,
                file_name,
                hint,
            } => CatalogInstallReply::WrongFileName(WrongFileNameDto {
                item_id: report.plan.item_id.clone(),
                item_name: report.plan.item_name.clone(),
                page_url: page_url.clone(),
                asset: asset.clone(),
                file_name: file_name.clone(),
                hint: hint.clone(),
            }),
            InstallState::NeedsChecksum {
                page_url,
                asset,
                file_name,
                hint,
            } => CatalogInstallReply::NeedsChecksum(NeedsChecksumDto {
                item_id: report.plan.item_id.clone(),
                item_name: report.plan.item_name.clone(),
                page_url: page_url.clone(),
                asset: asset.clone(),
                file_name: file_name.clone(),
                hint: hint.clone(),
            }),
        }
    }
}

impl From<&CatalogPlan> for PlanDto {
    fn from(plan: &CatalogPlan) -> Self {
        Self {
            item_id: plan.item_id.clone(),
            item_name: plan.item_name.clone(),
            instance_id: plan.instance_id.clone(),
            source: plan.source.describe(),
            file_name: plan.source.file_name().to_string(),
            release: plan.source.release().map(str::to_string),
            size: source_size(&plan.source),
            frameworks: plan.frameworks.iter().map(FrameworkDto::from).collect(),
            unmet_frameworks: plan
                .unmet_frameworks
                .iter()
                .map(UnmetFrameworkDto::from)
                .collect(),
            warnings: plan.warnings.clone(),
        }
    }
}

impl From<&FrameworkCheck> for FrameworkDto {
    fn from(check: &FrameworkCheck) -> Self {
        Self {
            framework: check.framework.clone(),
            name: check.name.clone(),
            min_version: check.min_version.clone(),
            found_version: check.found_version.clone(),
        }
    }
}

impl From<&UnmetFramework> for UnmetFrameworkDto {
    fn from(unmet: &UnmetFramework) -> Self {
        let (problem, found_version) = match &unmet.problem {
            FrameworkProblem::Absent => ("absent", None),
            FrameworkProblem::TooOld { found } => ("too_old", Some(found.clone())),
            FrameworkProblem::Undetectable => ("undetectable", None),
            FrameworkProblem::Undeclared { .. } => ("undeclared", None),
        };
        Self {
            framework: unmet.framework.clone(),
            name: unmet.name.clone(),
            min_version: unmet.min_version.clone(),
            problem,
            found_version,
            message: unmet.message.clone(),
            catalog_entry: unmet
                .catalog_entry
                .as_ref()
                .map(|entry| CatalogEntryRefDto {
                    id: entry.id.clone(),
                    name: entry.name.clone(),
                }),
        }
    }
}

impl From<&HashReport> for HashDto {
    fn from(hash: &HashReport) -> Self {
        Self {
            sha256: hash.sha256.clone(),
            verified: hash.verified,
            basis: hash.basis.clone(),
            confirmed_past: hash.confirmed_past,
        }
    }
}

fn source_size(source: &PlannedSource) -> Option<u64> {
    match source {
        PlannedSource::GithubRelease { size, .. } | PlannedSource::DirectHash { size, .. } => *size,
        PlannedSource::ManualLink { .. } => None,
    }
}

// ---------------------------------------------------------------------------
// Looking for the file the player downloaded
// ---------------------------------------------------------------------------

/// Which entry's file to look for, and the instance whose store and version say which of the
/// entry's assets is this player's.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualDownloadLookupRequest {
    pub game_id: String,
    pub instance_id: String,
    pub entry_id: String,
}

/// A file of the entry that is in the player's Downloads folder, offered for the player's click.
/// Nothing is installed until they press Install, which runs the same install as choosing a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualDownloadFoundDto {
    pub file_name: String,
    /// The path to hand to the install as `filePath`.
    pub path: String,
    pub size: u64,
}

/// The look one open dialog is running: one entry at a time, holding the sizes seen at the previous
/// poll so a browser still writing a file is not offered it. Asking for another entry starts a new
/// look, which is what the dialog does each time the player presses "Open page".
#[derive(Clone, Default)]
pub struct ManualDownloads(Arc<Mutex<Option<ManualLook>>>);

struct ManualLook {
    entry_key: String,
    /// The pattern this instance's file must match, chosen the way the install chooses it. `None`
    /// when the entry matches the instance with no compatibility entry, so nothing is offered.
    asset: Option<String>,
    /// `None` when the folder could not even be chosen; later polls try again.
    look: Option<ManualDownloadLook>,
    /// Set once, so a folder Agora cannot read is logged once rather than every two seconds.
    logged: bool,
}

impl ManualLook {
    /// One poll. A folder Agora cannot read says nothing was found; it is never "the file is not
    /// there", and it is logged once.
    fn step(&mut self, ctx: &agora_core::ctx::Ctx) -> Option<ManualDownloadFoundDto> {
        // The install would refuse this instance on compatibility grounds: offering some other
        // build's file would be worse than saying nothing.
        self.asset.as_ref()?;
        if self.look.is_none() {
            match ManualDownloadLook::start(ctx) {
                Ok(started) => self.look = Some(started),
                Err(error) => {
                    self.report(&error);
                    return None;
                }
            }
        }
        let asset = self.asset.clone().expect("checked above");
        let look = self.look.as_mut().expect("started above");
        match look.look(&asset) {
            Ok(found) => found.map(|found| ManualDownloadFoundDto {
                file_name: found.file_name,
                path: found.path,
                size: found.size,
            }),
            Err(error) => {
                self.report(&error);
                None
            }
        }
    }

    fn report(&mut self, error: &download_watch::DownloadsError) {
        if !self.logged {
            eprintln!("[catalog] could not look in the Downloads folder: {error}");
            self.logged = true;
        }
    }
}

impl ManualDownloads {
    fn poll(
        &self,
        ctx: &agora_core::ctx::Ctx,
        entry_key: &str,
        item: &GameCatalogItem,
        instance_id: &str,
    ) -> Result<Option<ManualDownloadFoundDto>, GamesError> {
        let mut guard = self.0.lock().map_err(|_| {
            GamesError::new(
                TASK_FAILED,
                "Looking in the Downloads folder is unavailable.",
            )
        })?;
        if guard
            .as_ref()
            .is_none_or(|running| running.entry_key != entry_key)
        {
            // Resolved once per dialog: the entry and the instance cannot change while it is open,
            // and the choice reads the instance's runtime, which is not free.
            let asset = catalog_install::manual_asset_for_instance(ctx, item, instance_id)
                .map_err(GamesError::from)?
                .map(str::to_string);
            *guard = Some(ManualLook {
                entry_key: entry_key.to_string(),
                asset,
                look: None,
                logged: false,
            });
        }
        let running = guard.as_mut().expect("started above");
        Ok(running.step(ctx))
    }
}

/// The newest file of a `manual_link` entry that is in the player's Downloads folder, for the
/// dialog's offer while it is open. The file is the one the entry names for *this instance's* store
/// and version, chosen by the same core rule an install uses, so an entry with three assets (Skyrim
/// Together) offers only the player's build; an instance no asset matches is offered nothing.
///
/// The folder is the "Notice mod downloads" folder when the player chose one, else their Downloads
/// folder; that setting does not have to be on, because the player asked for this one file by
/// pressing "Open page".
///
/// It reads names and sizes in that one folder, never its subfolders, and never opens, moves or
/// deletes a file. A downloaded file is offered once two polls see the same size, so one still being
/// written is left alone, and a partial download is skipped by its extension.
#[tauri::command]
pub async fn games_catalog_manual_download_lookup(
    app: tauri::AppHandle,
    looker: tauri::State<'_, ManualDownloads>,
    request: ManualDownloadLookupRequest,
) -> Result<Option<ManualDownloadFoundDto>, GamesError> {
    let ctx = crate::core_context(&app)?;
    let game = known_game(&ctx.games, &request.game_id)?;
    let svc = RegistryService::new(ctx.clone());
    let item = svc
        .get_game_item_for_install(&request.entry_id)?
        .ok_or_else(|| {
            GamesError::new(
                NO_ENTRY,
                format!(
                    "There is no catalog entry '{}'. Reload the Library to see the entries for this game.",
                    request.entry_id
                ),
            )
        })?;
    if item.game != game {
        return Err(GamesError::new(
            BAD_GAME,
            format!("'{}' is an entry for {}, not {game}.", item.id, item.game),
        ));
    }
    let entry_key = format!("{game}\u{1}{}\u{1}{}", item.id, request.instance_id);
    let instance_id = request.instance_id;
    let looker = looker.inner().clone();
    tokio::task::spawn_blocking(move || looker.poll(&ctx, &entry_key, &item, &instance_id))
        .await
        .map_err(|_| {
            GamesError::new(
                TASK_FAILED,
                "Looking in the Downloads folder did not finish.",
            )
        })?
}

// ---------------------------------------------------------------------------
// Shared checks
// ---------------------------------------------------------------------------

/// The id of a game this catalog serves. Minecraft and unknown games are refused by name, so a
/// wrong id is never answered with an empty catalog.
fn known_game(games: &GameRegistry, game_id: &str) -> Result<String, GamesError> {
    let trimmed = game_id.trim();
    if trimmed == MINECRAFT {
        return Err(GamesError::new(
            BAD_GAME,
            "Minecraft's catalog is browsed in Browse, not in a game's Library.",
        ));
    }
    if !games.games().any(|game| game.id.as_str() == trimmed) {
        return Err(GamesError::new(
            BAD_GAME,
            format!("Agora does not support a game called '{trimmed}'."),
        ));
    }
    Ok(trimmed.to_string())
}

fn core_failed(error: impl std::fmt::Display) -> GamesError {
    GamesError::new(CORE_FAILED, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agora_core::game_registry::PackageSource;

    fn registry() -> GameRegistry {
        let mut builder = GameRegistry::builder();
        builder
            .add(
                PackageSource::Compiled {
                    crate_name: "agora-game-creation".to_string(),
                },
                agora_game_creation::game_package(),
            )
            .expect("the Creation Engine package registers");
        builder.build()
    }

    #[test]
    fn a_supported_game_is_accepted_with_surrounding_space_trimmed() {
        let games = registry();
        assert_eq!(known_game(&games, "skyrim-se").unwrap(), "skyrim-se");
        assert_eq!(known_game(&games, "  skyrim-se \n").unwrap(), "skyrim-se");
    }

    #[test]
    fn minecraft_empty_unknown_and_wrong_case_games_are_refused_by_name() {
        let games = registry();
        // Minecraft gets its own sentence, pointing at Browse; the others name the game.
        let minecraft = known_game(&games, "minecraft").expect_err("minecraft");
        assert_eq!(minecraft.code, BAD_GAME);
        assert!(
            minecraft.message.contains("Browse"),
            "{}",
            minecraft.message
        );
        for bad in ["", "   ", "no-such-game", "Skyrim-SE"] {
            let error = known_game(&games, bad).expect_err(bad);
            assert_eq!(error.code, BAD_GAME, "{bad:?}");
            assert!(
                error.message.contains("does not support"),
                "{bad:?}: {}",
                error.message
            );
        }
    }

    #[test]
    fn a_requirement_shows_the_name_the_game_gives_it_and_falls_back_to_its_id() {
        let games = registry();
        assert_eq!(
            framework_name(&games, "skyrim-se", "skse"),
            "Skyrim Script Extender"
        );
        assert_eq!(framework_name(&games, "skyrim-se", "no-such"), "no-such");
        assert_eq!(framework_name(&games, "no-such-game", "skse"), "skse");
        assert_eq!(
            framework_name(&games, "skyrim-se", "Not A Valid Id!"),
            "Not A Valid Id!"
        );
    }

    #[test]
    fn an_unmet_framework_reaches_the_screen_with_its_kind_words_and_link() {
        let unmet = |problem| UnmetFramework {
            framework: "skse".into(),
            name: "Skyrim Script Extender".into(),
            min_version: Some("2.2.6".into()),
            problem,
            catalog_entry: Some(agora_core::catalog_install::CatalogEntryRef {
                id: "skse64".into(),
                name: "SKSE64".into(),
            }),
            message: "This mod needs it.".into(),
        };
        let value =
            serde_json::to_value(UnmetFrameworkDto::from(&unmet(FrameworkProblem::TooOld {
                found: "2.2.5".into(),
            })))
            .unwrap();
        assert_eq!(value["problem"], "too_old");
        assert_eq!(value["foundVersion"], "2.2.5");
        assert_eq!(value["minVersion"], "2.2.6");
        assert_eq!(value["message"], "This mod needs it.");
        assert_eq!(value["catalogEntry"]["id"], "skse64");
        for (problem, kind) in [
            (FrameworkProblem::Absent, "absent"),
            (FrameworkProblem::Undetectable, "undetectable"),
            (
                FrameworkProblem::Undeclared { malformed: None },
                "undeclared",
            ),
        ] {
            assert_eq!(UnmetFrameworkDto::from(&unmet(problem)).problem, kind);
        }
    }

    #[test]
    fn the_override_defaults_to_nothing_a_request_must_name_it() {
        let request = serde_json::json!({
            "gameId": "skyrim-se",
            "instanceId": "i",
            "entryId": "e",
            "installAnyway": true,
            "dryRun": false,
        });
        // A request that does not say is refused here, rather than read as either answer.
        assert!(serde_json::from_value::<CatalogInstallRequest>(request).is_err());
    }

    #[test]
    fn a_placed_install_names_its_state_and_its_hash_basis() {
        let hash = HashDto {
            sha256: "ab".repeat(32),
            verified: false,
            basis: "no published hash; told and remembered".into(),
            confirmed_past: None,
        };
        let value = serde_json::to_value(CatalogInstallReply::Placed(PlacedDto {
            plan: PlanDto {
                item_id: "skse".into(),
                item_name: "SKSE".into(),
                instance_id: "inst-1".into(),
                source: "direct download https://example.invalid/skse.7z".into(),
                file_name: "skse.7z".into(),
                release: None,
                size: Some(10),
                frameworks: vec![],
                unmet_frameworks: vec![],
                warnings: vec![],
            },
            content_item_id: "c-1".into(),
            mount_path: "Data".into(),
            stored_size: 20,
            hash,
        }))
        .unwrap();
        assert_eq!(value["state"], "placed");
        assert_eq!(value["itemName"], "SKSE");
        // The download size and the stored size are different numbers and both survive.
        assert_eq!(
            value["size"], 10,
            "the plan's download size is not replaced"
        );
        assert_eq!(value["storedSize"], 20);
        assert_eq!(value["hash"]["verified"], false);
        assert_eq!(
            value["hash"]["basis"],
            "no published hash; told and remembered"
        );
    }

    /// The Browse page's listing is pinned by a fixture both sides read
    /// (`desktop/src/features/games/catalog/fixtures/catalog-listing.json`): this test serializes a
    /// real reply and compares it with the file, and the TypeScript test feeds the same file to
    /// `listCatalogEntries`. Browse refuses anything else rather than showing an empty catalog.
    #[test]
    fn the_catalog_listing_replies_in_the_shape_browse_parses() {
        let listing = CatalogListing {
            entries: vec![CatalogEntryDto {
                id: "skyui".to_string(),
                name: "SkyUI".to_string(),
                author: Some("SkyUI Team".to_string()),
                description: Some("A better interface for Skyrim.".to_string()),
                download_strategy: "manual_link".to_string(),
                status: "published".to_string(),
                page_url: Some("https://example.invalid/skyui".to_string()),
                compatibility: vec![CompatibilityDto {
                    stores: vec!["steam".to_string()],
                    game_versions: vec!["1.6.1170".to_string()],
                    requires: vec![RequirementDto {
                        framework: "skse".to_string(),
                        name: "SKSE".to_string(),
                        min_version: Some("2.2.6".to_string()),
                    }],
                    asset: Some("SkyUI_5_2_SE".to_string()),
                    download_hint: Some("Pick the file named SkyUI_5_2_SE.".to_string()),
                }],
                content_type: "mod".to_string(),
                upvotes: 12,
                downvotes: 3,
                net_score: 9,
                is_immune: false,
                vote_issue_number: Some(47),
                curator_note: Some("Requires SKSE.".to_string()),
                categories: vec![
                    CatalogCategoryDto {
                        id: "interface".to_string(),
                        community: false,
                    },
                    CatalogCategoryDto {
                        id: "essentials".to_string(),
                        community: true,
                    },
                ],
                date_added: Some("2026-01-01T00:00:00+00:00".to_string()),
            }],
            instances: vec![InstanceChoiceDto {
                instance_id: "sky-1".to_string(),
                name: "Skyrim One".to_string(),
            }],
        };
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../src/features/games/catalog/fixtures/catalog-listing.json");
        let fixture: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{} could not be read: {error}", path.display())),
        )
        .expect("the fixture is JSON");
        assert_eq!(
            serde_json::to_value(listing).expect("the reply serializes"),
            fixture
        );
    }

    /// An entry `vote_issues.json` does not map carries `0` in the compiled governance summary, which
    /// is no issue at all. Core reads that as `None`, and the reply says `null`: a screen that saw
    /// `0` would offer a vote button for issue #0, which the vote command refuses.
    #[test]
    fn an_entry_with_no_vote_issue_replies_with_a_null_issue_number() {
        let item = GameCatalogItem {
            id: "skyui".into(),
            game: "skyrim-se".into(),
            name: "SkyUI".into(),
            author: None,
            content_type: "mod".into(),
            download_strategy: "manual_link".into(),
            source_identifier: "https://example.invalid/skyui".into(),
            sha256: None,
            download_sources: Vec::new(),
            game_compatibility: Vec::new(),
            provides_framework: None,
            description: None,
            license_id: None,
            page_url: None,
            icon_url: None,
            status: "active".into(),
            date_added: None,
            upvotes: 0,
            downvotes: 0,
            net_score: 0,
            is_immune: false,
            curator_note: None,
            categories: Vec::new(),
            vote_issue_number: None,
        };
        let value = serde_json::to_value(CatalogEntryDto::new(&registry(), &item))
            .expect("the entry serializes");
        assert_eq!(value["voteIssueNumber"], serde_json::Value::Null);
        assert!(
            value.get("voteIssueNumber").is_some(),
            "the field is there and null, not dropped"
        );
    }

    /// A folder Agora cannot read is "nothing found" on the screen and never "the file is not on its
    /// way"; the reason is logged once, however many polls follow.
    #[test]
    fn a_folder_that_cannot_be_read_says_nothing_was_found_and_is_logged_once() {
        let root = tempfile::tempdir().unwrap();
        let ctx = agora_core::ctx::Ctx::for_testing(root.path().to_path_buf());
        let not_a_folder = root.path().join("Downloads");
        std::fs::write(&not_a_folder, b"not a folder").unwrap();
        let mut look = ManualLook {
            entry_key: "skyrim-se\u{1}skse\u{1}inst-1".into(),
            asset: Some("*-30379-*".into()),
            look: Some(download_watch::ManualDownloadLook::in_folder(not_a_folder)),
            logged: false,
        };

        assert_eq!(look.step(&ctx), None);
        assert!(look.logged, "the reason is logged");
        assert_eq!(look.step(&ctx), None, "and it stays quiet");
    }

    /// The instance matches no compatibility entry, so the install would refuse it on compatibility
    /// grounds. The look offers nothing, even with a matching file in the folder: another build's
    /// file would be worse than silence.
    #[test]
    fn a_look_with_no_matching_compatibility_entry_offers_nothing() {
        let root = tempfile::tempdir().unwrap();
        let ctx = agora_core::ctx::Ctx::for_testing(root.path().to_path_buf());
        let downloads = root.path().join("Downloads");
        std::fs::create_dir(&downloads).unwrap();
        std::fs::write(
            downloads.join("SkyrimTogether-1.6.1170-windows-x64.zip"),
            b"a download",
        )
        .unwrap();
        let mut look = ManualLook {
            entry_key: "skyrim-se\u{1}skyrim-together\u{1}inst-1".into(),
            asset: None,
            look: Some(download_watch::ManualDownloadLook::in_folder(downloads)),
            logged: false,
        };

        assert_eq!(look.step(&ctx), None);
        assert_eq!(look.step(&ctx), None, "and it keeps saying nothing");
    }

    /// The Downloads offer is pinned the same way (`fixtures/manual-download-found.json`): a real
    /// reply, and the file the TypeScript test parses with `lookupManualDownload`. A field the reply
    /// renamed would reach the dialog as `undefined`.
    #[test]
    fn the_downloads_offer_replies_in_the_shape_the_dialog_parses() {
        let name = "Skyrim Script Extender (SKSE64) Steam 30379 2.3.1 1756313528.7z";
        let found = ManualDownloadFoundDto {
            file_name: name.to_string(),
            path: format!("C:/Users/player/Downloads/{name}"),
            size: 1245184,
        };
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../src/features/games/catalog/fixtures/manual-download-found.json");
        let fixture: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{} could not be read: {error}", path.display())),
        )
        .expect("the fixture is JSON");
        assert_eq!(
            serde_json::to_value(found).expect("the reply serializes"),
            fixture
        );
    }
}
