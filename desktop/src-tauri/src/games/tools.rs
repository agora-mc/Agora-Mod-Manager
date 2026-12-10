//! Tools: external programs (such as Nemesis or BodySlide) that write into an instance, with their
//! output tracked so it can be diffed, rolled back, removed or swapped (MASTER_SPEC §26.9).
//! Owned by the `tools` slice.
//!
//! Each command is an adapter over agora-core's `game_tools`, `game_tool_copy` and `game_tool_swap`.
//! Core decides how the tool can run. If a run needs the user's decision, the adapter returns a
//! reply that the tool card can act on.

use std::collections::HashSet;
use std::path::Path;

use agora_core::ctx::Ctx;
use agora_core::game_launch::SystemLauncher;
use agora_core::game_tool_copy::{self, CopyKind, SwapCosts};
use agora_core::game_tool_swap::{self, PendingSwap};
use agora_core::game_tools::{
    self, CaptureMethod, CaptureMode, OutputFinding, OutputStatus, RunOutcome, ToolError,
    ToolOffer, ToolOutputRecord, ToolState,
};
use agora_core::game_user_tools::{self, CandidateSource, NewUserTool, ToolCandidate, UserTool};
use agora_game_api::{GameDefinition, ToolId};
use serde::Serialize;
use tauri::ipc::JavaScriptChannelId;

use super::error::{GamesError, CORE_FAILED, TASK_FAILED};

/// The request names a tool or a capture the tools cannot act on.
pub const INVALID_REQUEST: &str = "invalid_request";
/// The instance (or its game) is not known to this install.
pub const NOT_FOUND: &str = "not_found";
/// A full-copy swap was asked for without its costs having been shown and accepted.
pub const SWAP_NOT_CONFIRMED: &str = "swap_not_confirmed";

/// The tools present in the instance (MASTER_SPEC §26.9): each declared tool a mod (or the game)
/// provides, and each one with output here. A declared tool nobody installed is not a row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsView {
    pub instance_id: String,
    pub tools: Vec<ToolRow>,
    /// The names of every tool the game recognises, for the screen to say which tools appear on
    /// their own when they are installed as mods.
    pub known: Vec<String>,
}

/// One declared tool and the output the instance has for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolRow {
    pub tool_id: String,
    pub name: String,
    /// Still declared by the game's package. False for output whose tool the game no longer declares.
    pub declared: bool,
    pub current: Option<String>,
    pub previous: Option<String>,
    /// `None` when the instance has no output for the tool yet.
    pub status: Option<OutputStatus>,
    /// Another tool that conflicts with this one has enabled output as well.
    pub conflicts: bool,
    /// Whether the tool writes a generated layer or imports a whole mod.
    pub output_kind: OutputKind,
    /// The folder a mod-output tool writes, for the screen to say where it goes.
    pub output_folder: Option<String>,
    /// The deployment provides the tool's executable. False for a tool listed only for its output:
    /// the mod that had it was turned off or removed.
    pub installed: bool,
    /// Where the executable is in the game folder, when it is installed.
    pub exe: Option<String>,
    /// The mod that provides it. `None` for the game's own files, or when it is not installed.
    pub from_mod: Option<String>,
    /// The tool has nothing to build: the screen offers "Run", with no build status.
    pub run_only: bool,
    /// Whether the tool runs once for the instance or once per content item the player picks.
    pub scope: String,
    /// The values the tool asks the player for before it runs (MASTER_SPEC §30.12).
    pub inputs: Vec<ToolInputRow>,
    /// The values already saved for this instance, keyed by input id.
    pub input_values: std::collections::BTreeMap<String, String>,
}

/// One value a tool asks the player for, as the form reads it: `required`, `default`, `choices`
/// and `arg` are always sent, `null` or empty when the game's package left them out of its JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInputRow {
    pub id: String,
    pub label: String,
    pub kind: agora_game_api::ToolInputKind,
    pub required: bool,
    /// `None` when the input has no default to offer.
    pub default: Option<String>,
    /// The choices a `choice` input accepts. Empty for every other kind.
    pub choices: Vec<String>,
    /// The command-line argument the value is passed as, e.g. `--profile`.
    pub arg: Option<String>,
}

impl From<&agora_game_api::ToolInput> for ToolInputRow {
    fn from(input: &agora_game_api::ToolInput) -> Self {
        Self {
            id: input.id.clone(),
            label: input.label.clone(),
            kind: input.kind,
            required: input.required,
            default: input.default.clone(),
            choices: input.choices.clone(),
            arg: input.arg.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    GeneratedLayer,
    Mod,
}

/// What a run answered. `Finished` covers both a promoted run and a discarded one; `outcome.promoted`
/// says which. The other replies ask the user for a decision before the tool starts.
#[derive(Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RunResult {
    /// Boxed: a finished run's report is much larger than the two questions, and clippy holds the enum to that.
    Finished {
        outcome: Box<RunReport>,
    },
    VfsRefused {
        reason: String,
        /// The tier that can run instead: `links` or `swap`. `None` when there is no such tier.
        next: Option<CaptureMode>,
        offers: Vec<OfferDto>,
    },
    NeedsSwap {
        tool: String,
    },
    BusyPrefix {
        message: String,
    },
    /// A mod-output tool's folder already holds files. Nothing ran; the person chooses between moving
    /// it aside and cancelling.
    OutputFolderNotEmpty {
        folder: String,
        aside: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunReport {
    pub tool_id: String,
    pub name: String,
    pub run: String,
    pub capture: CaptureMethod,
    pub capture_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dpi_warning: Option<String>,
    pub promoted: bool,
    pub current: Option<String>,
    pub previous: Option<String>,
    pub written: Vec<String>,
    pub deleted: Vec<String>,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub failed_folder: Option<String>,
    pub failure: Option<String>,
    pub copied_layer: Option<String>,
    pub install_changes: InstallChangesDto,
    pub swap: Option<SwapReportDto>,
    pub offers: Vec<OfferDto>,
    pub unchanged_dropped: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallChangesDto {
    pub created: Vec<String>,
    pub changed: Vec<String>,
    pub deleted: Vec<String>,
    pub may_be_incomplete: bool,
    pub unavailable: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapReportDto {
    pub copy: CopyKind,
    pub copied_in_files: usize,
    pub copied_in_bytes: u64,
    pub captured_files: usize,
    pub deleted_files: usize,
    pub refreshed_files: usize,
    pub refreshed_bytes: u64,
}

/// Something a tool that keeps failing can try next. Shown and asked about, never applied on its own.
#[derive(Debug, Serialize)]
#[serde(
    tag = "offer",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum OfferDto {
    CopySwap { costs: SwapCostsDto },
    SwitchToLinks,
}

/// What the full-copy swap would cost, before it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapCostsDto {
    pub install_dir: String,
    pub data_files: usize,
    pub data_bytes: u64,
    pub same_volume: bool,
    pub copy_kind: CopyKind,
    pub copy_folder: String,
    pub kept_copy_exists: bool,
    pub copy_files: usize,
    pub copy_bytes: u64,
    /// `None` when the free space on the copy's volume cannot be read.
    pub free_bytes: Option<u64>,
    pub steam_running: bool,
}

/// Whether a swap was interrupted and is waiting to be put back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapStatus {
    pub interrupted: Option<InterruptedSwap>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InterruptedSwap {
    /// The tool whose swap was interrupted. `None` when its journal cannot be read, so the tool is unknown.
    pub tool: Option<String>,
    /// A process is still running from the install folder, so the swap cannot be put back yet.
    pub running: bool,
    /// Why the journal cannot be read, when it cannot.
    pub unreadable: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffDto {
    pub tool_id: String,
    pub previous: String,
    pub current: String,
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveReply {
    pub removed_generations: Vec<String>,
    pub view: ToolsView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReply {
    /// The tools whose interrupted swap was put back.
    pub restored_tools: Vec<String>,
}

/// One tool the person added to the instance's own list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserToolRow {
    pub id: String,
    /// The id the tool runs under, namespaced away from the game's declared tools.
    pub tool_id: String,
    pub name: String,
    /// Game-relative path, with forward slashes, or an absolute path the person chose.
    pub exe: String,
    pub args: Vec<String>,
    pub known_tool_id: Option<String>,
    pub output_is_mod: bool,
    pub output_folder: Option<String>,
    /// The executable is not there now: its mod was turned off or removed, or the file outside the
    /// game was moved. The tool stays in the list until the person removes it.
    pub missing: bool,
    /// The person said it builds files the game reads, so its output is tracked as a build.
    pub keeps_output: bool,
}

/// The instance's own tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserToolsView {
    pub instance_id: String,
    pub tools: Vec<UserToolRow>,
}

/// One executable `Find tools` offers, for the person to confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCandidateRow {
    pub exe: String,
    pub mod_id: String,
    pub mod_name: String,
    pub source: CandidateSource,
    pub known_tool_id: Option<String>,
    pub suggested_name: String,
    pub already_added: bool,
}

fn user_tool_row(tool: UserTool, present: bool) -> Result<UserToolRow, GamesError> {
    // A saved id Agora cannot read is a broken record, not a tool with no id: say so.
    let tool_id = game_tools::user_tool_id(&tool.id)
        .map(|id| id.to_string())
        .map_err(core_error)?;
    Ok(UserToolRow {
        id: tool.id,
        tool_id,
        name: tool.name,
        exe: tool.exe,
        args: tool.args,
        known_tool_id: tool.known_tool_id,
        output_is_mod: tool.output_is_mod,
        output_folder: tool.output_folder,
        missing: !present,
        keeps_output: tool.keeps_output,
    })
}

fn user_tools_view(
    instance_id: &str,
    tools: Vec<(UserTool, bool)>,
) -> Result<UserToolsView, GamesError> {
    Ok(UserToolsView {
        instance_id: instance_id.to_string(),
        tools: tools
            .into_iter()
            .map(|(tool, present)| user_tool_row(tool, present))
            .collect::<Result<Vec<_>, _>>()?,
    })
}

/// The instance's own tools, each saying whether its executable is there now.
fn user_tools_of(ctx: &Ctx, instance_id: &str) -> Result<UserToolsView, GamesError> {
    let game = definition_of(ctx, instance_id)?;
    let tools = game_user_tools::list_with_presence(ctx, instance_id, &game).map_err(core_error)?;
    user_tools_view(instance_id, tools)
}

fn candidate_row(candidate: ToolCandidate) -> ToolCandidateRow {
    ToolCandidateRow {
        exe: candidate.exe,
        mod_id: candidate.mod_id,
        mod_name: candidate.mod_name,
        source: candidate.source,
        known_tool_id: candidate.known_tool_id,
        suggested_name: candidate.suggested_name,
        already_added: candidate.already_added,
    }
}

fn core_error(error: impl std::fmt::Display) -> GamesError {
    GamesError::new(CORE_FAILED, error.to_string())
}

/// Run `work` on a blocking thread with the core context. Tool runs and swaps are slow file work.
async fn with_ctx<T, F>(app: tauri::AppHandle, work: F) -> Result<T, GamesError>
where
    F: FnOnce(Ctx) -> Result<T, GamesError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let ctx = crate::core_context(&app)?;
        work(ctx)
    })
    .await
    .map_err(|_| GamesError::new(TASK_FAILED, "The tools work did not finish."))?
}

/// The game an instance belongs to, read from the instance. An unknown instance is an error, never
/// an empty tool list.
fn definition_of(ctx: &Ctx, instance_id: &str) -> Result<GameDefinition, GamesError> {
    let record = agora_core::game_instance::get(ctx, instance_id)
        .map_err(core_error)?
        .ok_or_else(|| {
            GamesError::new(
                NOT_FOUND,
                format!("Instance '{instance_id}' was not found."),
            )
        })?;
    ctx.games
        .game(&record.game)
        .cloned()
        .ok_or_else(|| core_error(format!("the game '{}' is not known here", record.game)))
}

fn tool_id_of(tool: &str) -> Result<ToolId, GamesError> {
    ToolId::new(tool).map_err(|e| GamesError::new(INVALID_REQUEST, e.to_string()))
}

/// The capture a run uses, by the name the screen sends (`auto`, `vfs`, `links`, `swap`).
pub fn parse_capture(capture: &str) -> Result<CaptureMode, GamesError> {
    CaptureMode::parse(capture).ok_or_else(|| {
        GamesError::new(
            INVALID_REQUEST,
            format!("capture must be auto, vfs, links or swap, not '{capture}'."),
        )
    })
}

/// A run that follows a refusal has to say what was refused. An empty or blank reason is refused here,
/// because the screen's own check is not the only thing standing between a click and the run.
pub fn require_named_refusal(refusal: Option<&str>) -> Result<(), GamesError> {
    match refusal {
        Some(reason) if reason.trim().is_empty() => Err(GamesError::new(
            INVALID_REQUEST,
            "A run that follows a refusal has to say what was refused.",
        )),
        _ => Ok(()),
    }
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The rows of a tool list, with the conflict flags the output findings carry. Only the tools
/// present in the instance are rows (see [`ToolState::is_present`]).
pub fn tools_view(
    instance_id: String,
    states: Vec<ToolState>,
    findings: &[OutputFinding],
    known: Vec<String>,
) -> ToolsView {
    let conflicting: HashSet<&str> = findings
        .iter()
        .filter(|finding| finding.status == OutputStatus::Conflict)
        .map(|finding| finding.tool.as_str())
        .collect();
    let tools = states
        .into_iter()
        .filter(ToolState::is_present)
        .map(|state| {
            let (output_kind, output_folder) = match &state.output {
                agora_game_api::ToolOutput::GeneratedLayer => (OutputKind::GeneratedLayer, None),
                agora_game_api::ToolOutput::Mod { folder, .. } => {
                    (OutputKind::Mod, Some(folder.clone()))
                }
            };
            ToolRow {
                conflicts: conflicting.contains(state.tool.as_str()),
                tool_id: state.tool,
                name: state.name,
                declared: state.declared,
                current: state.current,
                previous: state.previous,
                status: state.status,
                output_kind,
                output_folder,
                installed: state.found.is_some(),
                exe: state.found.as_ref().map(|found| found.exe.clone()),
                from_mod: state
                    .found
                    .as_ref()
                    .map(|found| found.mod_name.clone())
                    .filter(|name| !name.is_empty()),
                run_only: state.run_only,
                scope: "instance".to_string(),
                inputs: Vec::new(),
                input_values: std::collections::BTreeMap::new(),
            }
        })
        .collect();
    ToolsView {
        instance_id,
        tools,
        known,
    }
}

fn view_of(ctx: &Ctx, instance_id: &str, game: &GameDefinition) -> Result<ToolsView, GamesError> {
    let (states, findings) =
        game_tools::list_and_findings(ctx, instance_id, game).map_err(core_error)?;
    let known = game
        .tool_ids
        .iter()
        .filter_map(|id| ctx.games.tool(&game.id, id).map(|tool| tool.name.clone()))
        .collect();
    let mut view = tools_view(instance_id.to_string(), states, &findings, known);
    // Declared inputs, scope and saved values come from the package, not the output record.
    let stored = game_tools::read_tool_inputs(ctx, instance_id).map_err(core_error)?;
    for row in &mut view.tools {
        if let Some(tool) = ctx.games.tool(
            &game.id,
            &ToolId::new(row.tool_id.clone()).map_err(core_error)?,
        ) {
            row.scope = match tool.scope {
                agora_game_api::ToolScope::Instance => "instance".to_string(),
                agora_game_api::ToolScope::Item => "item".to_string(),
            };
            row.inputs = tool.inputs.iter().map(ToolInputRow::from).collect();
            row.input_values = stored.get(&row.tool_id).cloned().unwrap_or_default();
        }
    }
    Ok(view)
}

impl From<&SwapCosts> for SwapCostsDto {
    fn from(costs: &SwapCosts) -> Self {
        Self {
            install_dir: display_path(&costs.install_dir),
            data_files: costs.data_files,
            data_bytes: costs.data_bytes,
            same_volume: costs.same_volume,
            copy_kind: costs.copy_kind,
            copy_folder: display_path(&costs.copy_folder),
            kept_copy_exists: costs.kept_copy_exists,
            copy_files: costs.copy_files,
            copy_bytes: costs.copy_bytes,
            free_bytes: costs.free_bytes,
            steam_running: costs.steam_running,
        }
    }
}

impl From<&ToolOffer> for OfferDto {
    fn from(offer: &ToolOffer) -> Self {
        match offer {
            ToolOffer::CopySwap { costs } => OfferDto::CopySwap {
                costs: SwapCostsDto::from(costs),
            },
            ToolOffer::SwitchToLinks => OfferDto::SwitchToLinks,
        }
    }
}

fn run_report(outcome: &RunOutcome) -> RunReport {
    RunReport {
        tool_id: outcome.tool.clone(),
        name: outcome.name.clone(),
        run: outcome.run.clone(),
        capture: outcome.capture,
        capture_reason: outcome.capture_reason.clone(),
        dpi_warning: outcome.dpi_warning.clone(),
        promoted: outcome.promoted,
        current: outcome.current.clone(),
        previous: outcome.previous.clone(),
        written: outcome.written.clone(),
        deleted: outcome.deleted.clone(),
        exit_code: outcome.exit_code,
        cancelled: outcome.cancelled,
        failed_folder: outcome.failed_folder.as_deref().map(display_path),
        failure: outcome.failure.clone(),
        copied_layer: outcome.copied_layer.clone(),
        install_changes: InstallChangesDto {
            created: outcome.install_changes.created.clone(),
            changed: outcome.install_changes.changed.clone(),
            deleted: outcome.install_changes.deleted.clone(),
            may_be_incomplete: outcome.install_changes.may_be_incomplete,
            unavailable: outcome.install_changes.unavailable.clone(),
        },
        swap: outcome.swap.as_ref().map(|swap| SwapReportDto {
            copy: swap.copy,
            copied_in_files: swap.copied_in_files,
            copied_in_bytes: swap.copied_in_bytes,
            captured_files: swap.captured_files,
            deleted_files: swap.deleted_files,
            refreshed_files: swap.refreshed_files,
            refreshed_bytes: swap.refreshed_bytes,
        }),
        offers: outcome.offers.iter().map(OfferDto::from).collect(),
        unchanged_dropped: outcome.unchanged_dropped,
    }
}

/// Map a run's result to the reply the screen acts on.
pub fn run_reply(result: Result<RunOutcome, ToolError>) -> Result<RunResult, GamesError> {
    match result {
        Ok(outcome) => Ok(RunResult::Finished {
            outcome: Box::new(run_report(&outcome)),
        }),
        Err(ToolError::VfsUnavailable {
            reason,
            next,
            offers,
        }) => Ok(RunResult::VfsRefused {
            reason,
            next,
            offers: offers.iter().map(OfferDto::from).collect(),
        }),
        Err(ToolError::InstallPathNeedsSwap { tool, .. }) => Ok(RunResult::NeedsSwap { tool }),
        Err(ToolError::BusyPrefix { message }) => Ok(RunResult::BusyPrefix { message }),
        Err(ToolError::OutputFolderNotEmpty { folder, aside, .. }) => {
            Ok(RunResult::OutputFolderNotEmpty { folder, aside })
        }
        // Core refuses a swap whose costs were not shown and accepted; the screen is told by code.
        Err(ToolError::SwapNotConfirmed) => Err(GamesError::new(
            SWAP_NOT_CONFIRMED,
            "The full-copy swap was not confirmed. Its costs have to be shown and accepted before it runs.",
        )),
        Err(other) => Err(core_error(other)),
    }
}

/// The interrupted swap that concerns an instance. A journal that cannot be read may belong to any
/// instance of the game, so it is reported for the game rather than dropped.
pub fn interrupted_for(
    pending: &[PendingSwap],
    game: &str,
    instance_id: &str,
) -> Option<InterruptedSwap> {
    pending
        .iter()
        .filter(|swap| swap.game == game)
        .find_map(|swap| match (&swap.journal, &swap.read_error) {
            (Some(journal), _) if journal.instance_id == instance_id => Some(InterruptedSwap {
                tool: Some(journal.tool.clone()),
                running: swap.running,
                unreadable: None,
            }),
            (None, Some(error)) => Some(InterruptedSwap {
                tool: None,
                running: swap.running,
                unreadable: Some(error.clone()),
            }),
            _ => None,
        })
}

/// The tools the instance's game declares, with the output each has in this instance.
#[tauri::command]
pub async fn games_tools_list(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<ToolsView, GamesError> {
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        view_of(&ctx, &instance_id, &game)
    })
    .await
}

/// Save the values the player filled in for a tool's inputs. A blank value removes the saved one,
/// so the input's default applies again. Choices and flags are checked by core.
#[tauri::command]
pub async fn games_tools_save_inputs(
    app: tauri::AppHandle,
    instance_id: String,
    tool_id: String,
    values: std::collections::BTreeMap<String, String>,
    while_running: Option<bool>,
) -> Result<(), GamesError> {
    let tool = tool_id_of(&tool_id)?;
    let while_running = while_running.unwrap_or(false);
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        for (input_id, value) in values {
            if value.trim().is_empty() {
                game_tools::clear_tool_input_while_running(
                    &ctx,
                    &instance_id,
                    &tool,
                    &input_id,
                    while_running,
                )
                .map_err(core_error)?;
            } else {
                game_tools::set_tool_input_while_running(
                    &ctx,
                    &instance_id,
                    &game,
                    &tool,
                    &input_id,
                    &value,
                    while_running,
                )
                .map_err(core_error)?;
            }
        }
        Ok(())
    })
    .await
}

/// Run a tool in the instance. `refusal` is the reason the virtual file system gave, when the user has
/// chosen the tier that runs instead of it; `confirm_swap` says the swap's costs were shown and accepted.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn games_tools_run(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    instance_id: String,
    tool_id: String,
    capture: String,
    refusal: Option<String>,
    confirm_swap: bool,
    item_id: Option<String>,
    while_running: Option<bool>,
    scale: Option<u16>,
    end_running: Option<bool>,
    on_started: Option<JavaScriptChannelId>,
) -> Result<RunResult, GamesError> {
    let tool = tool_id_of(&tool_id)?;
    let capture = parse_capture(&capture)?;
    require_named_refusal(refusal.as_deref())?;
    let while_running = while_running.unwrap_or(false);
    let scale = scale.map_or(game_tools::ToolScale::Auto, game_tools::ToolScale::Screen);
    let options = game_tools::ToolRunOptions {
        scale,
        end_running: end_running.unwrap_or(false),
    };
    let started = on_started.map(|id| id.channel_on::<tauri::Wry, String>(webview));
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        let operation = register_tool_run(&ctx, &instance_id, started)?;
        let cancel = operation.token();
        let result = match (item_id.as_deref(), refusal) {
            (Some(item), _) => game_tools::run_for_item_while_running(
                &ctx,
                &instance_id,
                &game,
                &tool,
                item,
                capture,
                confirm_swap,
                &SystemLauncher,
                cancel,
                while_running,
                options,
            ),
            (None, Some(reason)) => game_tools::run_after_vfs_refusal_while_running(
                &ctx,
                &instance_id,
                &game,
                &tool,
                capture,
                confirm_swap,
                &reason,
                &SystemLauncher,
                cancel,
                while_running,
            ),
            (None, None) => game_tools::run_while_running(
                &ctx,
                &instance_id,
                &game,
                &tool,
                capture,
                confirm_swap,
                &SystemLauncher,
                cancel,
                while_running,
                options,
            ),
        };
        run_reply(result)
    })
    .await
}

/// Publish the operation ID only after the token is registered for `cancel_operation`.
fn register_tool_run(
    ctx: &Ctx,
    instance_id: &str,
    started: Option<tauri::ipc::Channel<String>>,
) -> Result<agora_core::operation_manager::OpHandle, GamesError> {
    let operation = ctx
        .operation_manager
        .register_for_instance("Run tool", instance_id);
    if let Some(started) = started {
        started.send(operation.id().0.clone()).map_err(core_error)?;
    }
    Ok(operation)
}

/// Roll the tool's output back to its previous generation. Nothing is deleted.
#[tauri::command]
pub async fn games_tools_rollback(
    app: tauri::AppHandle,
    instance_id: String,
    tool_id: String,
    while_running: Option<bool>,
) -> Result<ToolsView, GamesError> {
    let tool = tool_id_of(&tool_id)?;
    let while_running = while_running.unwrap_or(false);
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        game_tools::rollback_while_running(&ctx, &instance_id, &game, &tool, while_running)
            .map_err(core_error)?;
        view_of(&ctx, &instance_id, &game)
    })
    .await
}

/// Remove the tool's output from the instance, with its generations.
#[tauri::command]
pub async fn games_tools_remove(
    app: tauri::AppHandle,
    instance_id: String,
    tool_id: String,
    while_running: Option<bool>,
) -> Result<RemoveReply, GamesError> {
    let tool = tool_id_of(&tool_id)?;
    let while_running = while_running.unwrap_or(false);
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        let removed_generations =
            game_tools::remove_while_running(&ctx, &instance_id, &game, &tool, while_running)
                .map_err(core_error)?;
        let view = view_of(&ctx, &instance_id, &game)?;
        Ok(RemoveReply {
            removed_generations,
            view,
        })
    })
    .await
}

/// The files a tool's latest output added, changed and removed, against the generation before it.
#[tauri::command]
pub async fn games_tools_diff(
    app: tauri::AppHandle,
    instance_id: String,
    tool_id: String,
) -> Result<DiffDto, GamesError> {
    let tool = tool_id_of(&tool_id)?;
    with_ctx(app, move |ctx| {
        let report = game_tools::diff(&ctx, &instance_id, &tool).map_err(core_error)?;
        Ok(DiffDto {
            tool_id: report.tool,
            previous: report.previous,
            current: report.current,
            added: report.added,
            changed: report.changed,
            removed: report.removed,
        })
    })
    .await
}

/// What a full-copy swap of the instance would cost. Changes nothing.
#[tauri::command]
pub async fn games_tools_swap_costs(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<SwapCostsDto, GamesError> {
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        let costs = game_tool_copy::swap_costs(&ctx, &instance_id, &game).map_err(core_error)?;
        Ok(SwapCostsDto::from(&costs))
    })
    .await
}

/// Whether a swap of this instance was interrupted and is waiting to be put back.
#[tauri::command]
pub async fn games_tools_swap_status(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<SwapStatus, GamesError> {
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        let pending = game_tool_swap::pending(&ctx);
        Ok(SwapStatus {
            interrupted: interrupted_for(&pending, game.id.as_str(), &instance_id),
        })
    })
    .await
}

/// Put back the real Data folder of an interrupted swap. Refused while a process still runs from the
/// install folder, as core refuses it.
#[tauri::command]
pub async fn games_tools_swap_restore(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<RestoreReply, GamesError> {
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        let restored = game_tool_swap::recover_game(&ctx, &game).map_err(core_error)?;
        Ok(RestoreReply {
            restored_tools: restored.into_iter().map(|journal| journal.tool).collect(),
        })
    })
    .await
}

/// The tools the person added to this instance.
#[tauri::command]
pub async fn games_user_tools_list(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<UserToolsView, GamesError> {
    with_ctx(app, move |ctx| user_tools_of(&ctx, &instance_id)).await
}

/// Add one executable to the instance's own tools. Nothing is added until the person confirms.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn games_user_tools_add(
    app: tauri::AppHandle,
    instance_id: String,
    name: String,
    exe: String,
    args: Vec<String>,
    output_is_mod: bool,
    output_folder: Option<String>,
    keeps_output: bool,
    while_running: Option<bool>,
) -> Result<UserToolRow, GamesError> {
    let while_running = while_running.unwrap_or(false);
    with_ctx(app, move |ctx| {
        let tool = game_user_tools::add_while_running(
            &ctx,
            &instance_id,
            NewUserTool {
                name,
                exe,
                args,
                output_is_mod,
                output_folder,
                keeps_output,
            },
            while_running,
        )
        .map_err(core_error)?;
        // `add` accepts only an executable that is there, so a new tool is never missing.
        user_tool_row(tool, true)
    })
    .await
}

/// Remove a tool from the instance's own list. No files are deleted.
#[tauri::command]
pub async fn games_user_tools_remove(
    app: tauri::AppHandle,
    instance_id: String,
    id: String,
    while_running: Option<bool>,
) -> Result<UserToolsView, GamesError> {
    let while_running = while_running.unwrap_or(false);
    with_ctx(app, move |ctx| {
        game_user_tools::remove_while_running(&ctx, &instance_id, &id, while_running)
            .map_err(core_error)?;
        user_tools_of(&ctx, &instance_id)
    })
    .await
}

/// Look through the instance's enabled mods for executables. Suggests; adds nothing.
#[tauri::command]
pub async fn games_user_tools_find(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<Vec<ToolCandidateRow>, GamesError> {
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        let candidates =
            game_user_tools::find_candidates(&ctx, &instance_id, &game).map_err(core_error)?;
        Ok(candidates.into_iter().map(candidate_row).collect())
    })
    .await
}

/// One earlier output of a mod-output tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutputRow {
    pub item_id: String,
    pub name: String,
    pub added_at_unix_ms: i64,
}

fn output_rows(records: Vec<ToolOutputRecord>) -> Vec<ToolOutputRow> {
    records
        .into_iter()
        .map(|record| ToolOutputRow {
            item_id: record.item_id,
            name: record.name,
            added_at_unix_ms: record.added_at_unix_ms,
        })
        .collect()
}

/// A mod-output tool's earlier outputs, newest last.
#[tauri::command]
pub async fn games_tools_outputs(
    app: tauri::AppHandle,
    instance_id: String,
    tool_id: String,
) -> Result<Vec<ToolOutputRow>, GamesError> {
    let tool = tool_id_of(&tool_id)?;
    with_ctx(app, move |ctx| {
        let records =
            game_tools::list_tool_outputs(&ctx, &instance_id, &tool).map_err(core_error)?;
        Ok(output_rows(records))
    })
    .await
}

/// Point a mod-output tool's layer back at an earlier output.
#[tauri::command]
pub async fn games_tools_use_output(
    app: tauri::AppHandle,
    instance_id: String,
    tool_id: String,
    item_id: String,
    while_running: Option<bool>,
) -> Result<Vec<ToolOutputRow>, GamesError> {
    let tool = tool_id_of(&tool_id)?;
    let while_running = while_running.unwrap_or(false);
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        let records = game_tools::use_tool_output_while_running(
            &ctx,
            &instance_id,
            &game,
            &tool,
            &item_id,
            while_running,
        )
        .map_err(core_error)?;
        Ok(output_rows(records))
    })
    .await
}

/// Run one of the person's own tools through the same pipeline as a declared one.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn games_user_tools_run(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    instance_id: String,
    id: String,
    capture: String,
    refusal: Option<String>,
    confirm_swap: bool,
    move_aside: bool,
    while_running: Option<bool>,
    end_running: Option<bool>,
    on_started: Option<JavaScriptChannelId>,
) -> Result<RunResult, GamesError> {
    let capture = parse_capture(&capture)?;
    require_named_refusal(refusal.as_deref())?;
    let while_running = while_running.unwrap_or(false);
    let started = on_started.map(|id| id.channel_on::<tauri::Wry, String>(webview));
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        let operation = register_tool_run(&ctx, &instance_id, started)?;
        let cancel = operation.token();
        let result = match refusal {
            Some(reason) => game_tools::run_user_tool_after_vfs_refusal_while_running(
                &ctx,
                &instance_id,
                &game,
                &id,
                capture,
                confirm_swap,
                &reason,
                move_aside,
                &SystemLauncher,
                cancel,
                while_running,
            ),
            None => game_tools::run_user_tool_while_running(
                &ctx,
                &instance_id,
                &game,
                &id,
                capture,
                confirm_swap,
                move_aside,
                &SystemLauncher,
                cancel,
                while_running,
                end_running.unwrap_or(false),
            ),
        };
        run_reply(result)
    })
    .await
}

fn user_tool_tool_id(ctx: &Ctx, instance_id: &str, id: &str) -> Result<ToolId, GamesError> {
    let game = definition_of(ctx, instance_id)?;
    if !game_user_tools::list(ctx, instance_id)
        .map_err(core_error)?
        .iter()
        .any(|tool| tool.id == id)
    {
        return Err(GamesError::new(
            NOT_FOUND,
            format!("The instance has no user tool '{id}'."),
        ));
    }
    game_tools::user_tool_output_id(ctx, instance_id, &game, id).map_err(core_error)
}

/// A user tool's earlier mod outputs, newest last.
#[tauri::command]
pub async fn games_user_tools_outputs(
    app: tauri::AppHandle,
    instance_id: String,
    id: String,
) -> Result<Vec<ToolOutputRow>, GamesError> {
    with_ctx(app, move |ctx| {
        let tool = user_tool_tool_id(&ctx, &instance_id, &id)?;
        let records =
            game_tools::list_tool_outputs(&ctx, &instance_id, &tool).map_err(core_error)?;
        Ok(output_rows(records))
    })
    .await
}

/// Point a user tool's layer back at one of its earlier outputs.
#[tauri::command]
pub async fn games_user_tools_use_output(
    app: tauri::AppHandle,
    instance_id: String,
    id: String,
    item_id: String,
) -> Result<Vec<ToolOutputRow>, GamesError> {
    with_ctx(app, move |ctx| {
        let game = definition_of(&ctx, &instance_id)?;
        let tool = user_tool_tool_id(&ctx, &instance_id, &id)?;
        let records = game_tools::use_tool_output(&ctx, &instance_id, &game, &tool, &item_id)
            .map_err(core_error)?;
        Ok(output_rows(records))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use agora_core::game_tool_swap::SwapJournal;
    use agora_core::install_watch::InstallChanges;
    use std::path::PathBuf;

    fn outcome(promoted: bool) -> RunOutcome {
        RunOutcome {
            tool: "nemesis".into(),
            name: "Nemesis".into(),
            run: "0000000000001-abcd1234".into(),
            capture: CaptureMethod::Vfs,
            capture_reason: None,
            dpi_warning: None,
            promoted,
            current: Some("2".into()),
            previous: Some("1".into()),
            written: vec!["Data/meshes/a.hkx".into()],
            deleted: vec![],
            exit_code: Some(0),
            cancelled: false,
            failed_folder: None,
            failure: None,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            copied_layer: None,
            install_changes: InstallChanges::default(),
            swap: None,
            offers: vec![],
            unchanged_dropped: 0,
        }
    }

    fn costs() -> SwapCosts {
        SwapCosts {
            install_dir: PathBuf::from(r"D:\Games\Skyrim"),
            data_files: 10,
            data_bytes: 1024,
            same_volume: true,
            copy_kind: CopyKind::Kept,
            copy_folder: PathBuf::from(r"D:\Agora\swap"),
            kept_copy_exists: false,
            copy_files: 10,
            copy_bytes: 1024,
            free_bytes: None,
            steam_running: true,
        }
    }

    fn state(tool: &str, status: Option<OutputStatus>) -> ToolState {
        ToolState {
            tool: tool.into(),
            name: tool.into(),
            declared: true,
            output: agora_game_api::ToolOutput::GeneratedLayer,
            current: status.map(|_| "1".to_string()),
            previous: None,
            status,
            found: Some(agora_core::game_user_tools::FoundTool {
                exe: "Data/Nemesis_Engine/nemesis.exe".into(),
                mod_id: "item-1".into(),
                mod_name: "Nemesis".into(),
                at_declared_path: true,
            }),
            run_only: false,
        }
    }

    fn finding(tool: &str, status: OutputStatus) -> OutputFinding {
        OutputFinding {
            tool: tool.into(),
            generation: "1".into(),
            status,
            message: String::new(),
        }
    }

    #[test]
    fn capture_names_parse_and_hostile_ones_are_refused() {
        assert_eq!(parse_capture("auto").unwrap(), CaptureMode::Auto);
        assert_eq!(parse_capture(" Links ").unwrap(), CaptureMode::Links);
        assert_eq!(parse_capture("SWAP").unwrap(), CaptureMode::Swap);
        // Surrounding whitespace is trimmed by core's parser, so a newline around a name is not a hostile name.
        assert_eq!(parse_capture("swap\n").unwrap(), CaptureMode::Swap);
        for hostile in ["", "   ", "nemesis", "swap;rm", "swap extra", "vfs\0"] {
            let error = parse_capture(hostile).expect_err(hostile);
            assert_eq!(error.code, INVALID_REQUEST, "{hostile:?}");
        }
    }

    #[test]
    fn tool_ids_are_validated_before_any_work() {
        assert!(tool_id_of("nemesis").is_ok());
        for hostile in ["", "   ", "../evil", "Nemesis", "nemesis\\x", "a b"] {
            let error = tool_id_of(hostile).expect_err(hostile);
            assert_eq!(error.code, INVALID_REQUEST, "{hostile:?}");
        }
    }

    #[test]
    fn an_unconfirmed_swap_is_reported_by_its_own_code() {
        let refused = run_reply(Err(ToolError::SwapNotConfirmed)).expect_err("unconfirmed swap");
        assert_eq!(refused.code, SWAP_NOT_CONFIRMED);
    }

    #[test]
    fn a_run_after_a_refusal_must_name_the_refusal() {
        assert!(require_named_refusal(None).is_ok());
        assert!(require_named_refusal(Some("injection failed")).is_ok());
        for hostile in ["", "   ", "\n\t"] {
            let error = require_named_refusal(Some(hostile)).expect_err(hostile);
            assert_eq!(error.code, INVALID_REQUEST, "{hostile:?}");
        }
    }

    #[test]
    fn a_promoted_run_is_finished_and_a_discarded_one_says_why() {
        let mut discarded = outcome(false);
        discarded.failure = Some("exit code 3".into());
        discarded.failed_folder = Some(PathBuf::from(r"D:\x\failed-1"));
        match run_reply(Ok(discarded)).expect("a discarded run is an answer") {
            RunResult::Finished { outcome } => {
                assert!(!outcome.promoted);
                assert_eq!(outcome.failure.as_deref(), Some("exit code 3"));
                assert_eq!(outcome.failed_folder.as_deref(), Some(r"D:\x\failed-1"));
            }
            other => panic!("expected a finished run, got {other:?}"),
        }
    }

    #[test]
    fn a_refused_virtual_file_system_is_a_question_with_its_next_tier() {
        let error = ToolError::VfsUnavailable {
            reason: "injection failed".into(),
            next: Some(CaptureMode::Links),
            offers: vec![ToolOffer::SwitchToLinks],
        };
        match run_reply(Err(error)).expect("a refusal is a reply, not an error") {
            RunResult::VfsRefused {
                reason,
                next,
                offers,
            } => {
                assert_eq!(reason, "injection failed");
                assert_eq!(next, Some(CaptureMode::Links));
                assert!(matches!(offers.as_slice(), [OfferDto::SwitchToLinks]));
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_real_install_tool_asks_for_a_swap() {
        let error = ToolError::InstallPathNeedsSwap {
            tool: "bodyslide".into(),
            instance_id: "sk-1".into(),
        };
        match run_reply(Err(error)).expect("needs-swap is a reply") {
            RunResult::NeedsSwap { tool } => assert_eq!(tool, "bodyslide"),
            other => panic!("expected needs-swap, got {other:?}"),
        }
    }

    #[test]
    fn any_other_failure_is_an_error_that_says_what_failed() {
        let error = run_reply(Err(ToolError::Other("the game is running".into())))
            .expect_err("a real failure is an error");
        assert_eq!(error.code, CORE_FAILED);
        assert!(
            error.message.contains("the game is running"),
            "{}",
            error.message
        );
    }

    #[test]
    fn the_reply_is_camel_case_and_names_the_tier_and_offers() {
        let refusal = RunResult::VfsRefused {
            reason: "x".into(),
            next: Some(CaptureMode::Swap),
            offers: vec![OfferDto::CopySwap {
                costs: SwapCostsDto::from(&costs()),
            }],
        };
        let json = serde_json::to_value(&refusal).unwrap();
        assert_eq!(json["status"], "vfsRefused");
        assert_eq!(json["next"], "swap");
        assert_eq!(json["offers"][0]["offer"], "copySwap");
        assert_eq!(json["offers"][0]["costs"]["copyBytes"], 1024);
        assert_eq!(json["offers"][0]["costs"]["steamRunning"], true);
        assert_eq!(json["offers"][0]["costs"]["copyKind"], "kept");

        let finished = serde_json::to_value(RunResult::Finished {
            outcome: Box::new(run_report(&outcome(true))),
        })
        .unwrap();
        assert_eq!(finished["status"], "finished");
        assert_eq!(finished["outcome"]["capture"], "vfs");
        assert_eq!(finished["outcome"]["toolId"], "nemesis");
        assert_eq!(
            finished["outcome"]["installChanges"]["mayBeIncomplete"],
            false
        );
        assert!(finished["outcome"]["captureReason"].is_null());
    }

    #[test]
    fn a_conflict_marks_both_tools_and_a_stale_finding_marks_neither() {
        let states = vec![
            state("nemesis", Some(OutputStatus::Current)),
            state("pandora", Some(OutputStatus::Current)),
            state("bodyslide", Some(OutputStatus::Stale)),
        ];
        let findings = vec![
            finding("nemesis", OutputStatus::Conflict),
            finding("pandora", OutputStatus::Conflict),
            finding("bodyslide", OutputStatus::Stale),
        ];
        let view = tools_view("sk-1".into(), states, &findings, Vec::new());
        let by_id = |id: &str| {
            view.tools
                .iter()
                .find(|row| row.tool_id == id)
                .unwrap()
                .clone()
        };
        assert!(by_id("nemesis").conflicts);
        assert!(by_id("pandora").conflicts);
        assert!(!by_id("bodyslide").conflicts);
        assert_eq!(by_id("bodyslide").status, Some(OutputStatus::Stale));
    }

    #[test]
    fn a_tool_with_no_output_is_listed_as_not_built() {
        let view = tools_view("sk-1".into(), vec![state("nemesis", None)], &[], Vec::new());
        assert_eq!(view.tools[0].status, None);
        assert_eq!(view.tools[0].current, None);
        assert!(!view.tools[0].conflicts);
        assert!(view.tools[0].installed);
        assert_eq!(view.tools[0].from_mod.as_deref(), Some("Nemesis"));
    }

    #[test]
    fn a_declared_tool_nobody_installed_is_not_a_row_and_one_with_output_says_it_is_missing() {
        let not_installed = ToolState {
            found: None,
            ..state("bodyslide", None)
        };
        let orphaned = ToolState {
            found: None,
            current: Some("2".into()),
            ..state("pandora", Some(OutputStatus::Stale))
        };
        let view = tools_view(
            "sk-1".into(),
            vec![state("nemesis", None), not_installed, orphaned],
            &[],
            vec!["Nemesis".into(), "BodySlide".into(), "Pandora".into()],
        );
        let ids: Vec<&str> = view.tools.iter().map(|row| row.tool_id.as_str()).collect();
        assert_eq!(ids, vec!["nemesis", "pandora"]);
        assert!(!view.tools[1].installed);
        assert_eq!(view.tools[1].exe, None);
        assert_eq!(view.known.len(), 3);
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["tools"][0]["fromMod"], "Nemesis");
        assert_eq!(json["tools"][0]["exe"], "Data/Nemesis_Engine/nemesis.exe");
    }

    fn journal(instance_id: &str, tool: &str) -> SwapJournal {
        SwapJournal {
            envelope: game_tool_swap::new_envelope(
                &agora_core::lock_manager::LockResource::GameUserFiles(
                    agora_game_api::GameId::new("skyrim-se").unwrap(),
                    agora_game_api::StoreId::steam(),
                ),
            )
            .unwrap(),
            game: "skyrim-se".into(),
            store: "steam".into(),
            instance_id: instance_id.into(),
            tool: tool.into(),
            run: "run-1".into(),
            started_unix_ms: 0,
            install_dir: PathBuf::from(r"D:\Games\Skyrim"),
            real_data: PathBuf::from(r"D:\Games\Skyrim\Data"),
            aside: PathBuf::from(r"D:\Games\Skyrim\Data.agora-aside-run-1"),
            copy_kind: CopyKind::Kept,
            copy_dir: PathBuf::from(r"D:\Agora\swap\Data"),
            swap_dir: PathBuf::from(r"D:\Agora\swap"),
            processes: Vec::new(),
            process_groups: Vec::new(),
            real_identity: None,
            copy_identity: None,
        }
    }

    fn pending(journal: Option<SwapJournal>, read_error: Option<&str>) -> PendingSwap {
        PendingSwap {
            game: "skyrim-se".into(),
            store: "steam".into(),
            path: PathBuf::from(r"D:\Agora\journal.json"),
            journal,
            read_error: read_error.map(str::to_string),
            running: false,
        }
    }

    #[test]
    fn an_interrupted_swap_shows_for_its_own_instance_only() {
        let pending = vec![pending(Some(journal("sk-1", "bodyslide")), None)];
        let mine = interrupted_for(&pending, "skyrim-se", "sk-1").expect("its own swap shows");
        assert_eq!(mine.tool.as_deref(), Some("bodyslide"));
        assert_eq!(interrupted_for(&pending, "skyrim-se", "sk-2"), None);
        assert_eq!(interrupted_for(&pending, "fallout-4", "sk-1"), None);
    }

    #[test]
    fn an_unidentifiable_user_tool_is_an_error_not_a_row_with_an_empty_id() {
        let broken = UserTool {
            id: String::new(),
            name: "Mystery tool".into(),
            exe: "Data/tools/mystery.exe".into(),
            args: Vec::new(),
            known_tool_id: None,
            output_is_mod: false,
            output_folder: None,
            keeps_output: false,
        };

        let error = user_tool_row(broken, true).expect_err("an unreadable tool id is an error");
        assert_eq!(error.code, CORE_FAILED);
        assert!(
            error.message.contains("not a valid tool id"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_user_tools_view_names_each_tool_by_its_namespaced_id() {
        let tool = UserTool {
            id: "tool-1".into(),
            name: "FNIS".into(),
            exe: "Data/tools/fnis.exe".into(),
            args: vec!["-a".into()],
            known_tool_id: None,
            output_is_mod: false,
            output_folder: None,
            keeps_output: false,
        };

        let view = user_tools_view("sk-1", vec![(tool, false)]).expect("a readable tool lists");
        assert_eq!(view.tools[0].tool_id, "user-tool-1");
        assert!(view.tools[0].missing);
    }

    #[test]
    fn an_unreadable_journal_is_reported_for_its_game_not_dropped() {
        let pending = vec![pending(None, Some("bad json"))];
        let shown = interrupted_for(&pending, "skyrim-se", "sk-9").expect("unreadable is shown");
        assert_eq!(shown.tool, None);
        assert_eq!(shown.unreadable.as_deref(), Some("bad json"));
    }

    /// The tool list is pinned by a fixture both sides read
    /// (`desktop/src/features/games/tools/fixtures/tools-view.json`): this test serializes a real
    /// reply and compares it with the file, and the TypeScript test feeds the same file to
    /// `listGameTools`. A declared input travels as the page reads it, every field present: the
    /// form shows the choices and the default without asking whether they were sent, and the game
    /// package's own JSON leaves them out when they are empty.
    #[test]
    fn the_tool_list_replies_in_the_shape_the_screen_parses() {
        let input = agora_game_api::ToolInput {
            id: "profile".to_string(),
            label: "Profile".to_string(),
            kind: agora_game_api::ToolInputKind::Text,
            required: false,
            default: None,
            choices: Vec::new(),
            arg: None,
        };
        let view = ToolsView {
            instance_id: "sk-1".to_string(),
            tools: vec![ToolRow {
                tool_id: "nemesis".to_string(),
                name: "Nemesis".to_string(),
                declared: true,
                current: Some("generation-2".to_string()),
                previous: Some("generation-1".to_string()),
                status: Some(OutputStatus::Current),
                conflicts: false,
                output_kind: OutputKind::GeneratedLayer,
                output_folder: None,
                installed: true,
                exe: Some("Data/Nemesis_Engine/Nemesis Unlimited Behavior Engine.exe".to_string()),
                from_mod: Some("Nemesis Unlimited Behavior Engine".to_string()),
                run_only: false,
                scope: "instance".to_string(),
                inputs: vec![ToolInputRow::from(&input)],
                input_values: std::collections::BTreeMap::new(),
            }],
            known: vec!["Nemesis".to_string()],
        };
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../src/features/games/tools/fixtures/tools-view.json");
        let fixture: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{} could not be read: {error}", path.display())),
        )
        .expect("the fixture is JSON");
        assert_eq!(
            serde_json::to_value(view).expect("the reply serializes"),
            fixture
        );
    }
}
