use agora_core::ctx::Ctx;
use agora_core::game_wrap::{self, LaunchPlatform, PlatformLaunch};
use serde::Serialize;

use super::error::GamesError;
use super::instances::{core_failed, LaunchReply};

/// The Steam launch-options status the Linux instance page shows: whether the Agora wrapper is
/// in the game's launch options, and the exact text to paste when it is not. On other platforms
/// `supported` is false and the page shows nothing.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamLaunchInfo {
    pub supported: bool,
    pub app_id: Option<String>,
    pub expected: String,
    pub configured: Option<String>,
    pub wrapper_present: bool,
    pub files: Vec<String>,
    pub problems: Vec<String>,
    pub sandbox_warning: Option<String>,
}

pub(super) fn steam_status(
    app: &tauri::AppHandle,
    instance_id: &str,
) -> Result<SteamLaunchInfo, GamesError> {
    if !cfg!(target_os = "linux") {
        return Ok(no_steam_launch_options());
    }
    let ctx = crate::core_context(app)?;
    let status = match game_wrap::launch_status(&ctx, instance_id) {
        Ok(status) => status,
        Err(error @ (game_wrap::WrapError::NotSteam(_) | game_wrap::WrapError::Shortcut(_))) => {
            return Ok(SteamLaunchInfo {
                supported: true,
                app_id: None,
                expected: agora_core::game_discovery::steam::WRAPPER_TEXT.to_string(),
                configured: None,
                wrapper_present: false,
                files: Vec::new(),
                problems: vec![error.to_string()],
                sandbox_warning: None,
            });
        }
        Err(error) => return Err(core_failed(error.to_string())),
    };
    Ok(steam_launch_info(&status))
}

/// The last launch through `agora games wrap` for one instance, and that run's own log entry.
///
/// The wrapper writes an entry per run to `logs/wrap.log` and records the outcome beside the
/// instance, because Steam throws a game's standard error away: without this the page could not
/// say that a launch had no mods, or why. `supported` is false on every platform the wrapper does
/// not run on, where the page shows nothing.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LastWrap {
    pub supported: bool,
    /// When the run started, the stamp its log entry's header carries. `None` when the wrapper has
    /// not run this instance.
    pub at: Option<String>,
    /// True while the run has not ended: the wrapper recorded its start and wrote no end, so the
    /// game may still be running or the wrapper was stopped before it could say how it ended.
    pub started_only: bool,
    /// True when the game saw the instance's content, through the view or a step down.
    pub mods_applied: bool,
    /// How it ran: the view's mechanism, the step-down rung, or `untouched`.
    pub mechanism: String,
    /// Why the content was not shown, or why the view stepped down.
    pub note: Option<String>,
    /// The run's log entry, for "Show details".
    pub entry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<agora_core::wrap_log::LaunchRetry>,
}

impl LastWrap {
    /// Nothing to show: the wrapper does not run here.
    pub(super) fn not_on_this_platform() -> Self {
        Self {
            supported: false,
            at: None,
            started_only: false,
            mods_applied: true,
            mechanism: String::new(),
            note: None,
            entry: None,
            retry: None,
        }
    }

    /// The wrapper runs here but has not wrapped this instance yet.
    fn nothing_recorded() -> Self {
        Self {
            supported: true,
            ..Self::not_on_this_platform()
        }
    }
}

/// The last wrapper run recorded for an instance, read only.
pub(super) fn last_wrap(ctx: &Ctx, instance_id: &str) -> LastWrap {
    if !cfg!(target_os = "linux") {
        return LastWrap::not_on_this_platform();
    }
    match agora_core::wrap_log::read_last_launch(ctx, instance_id) {
        Some(record) => LastWrap {
            supported: true,
            at: Some(record.at),
            started_only: record.started_only,
            mods_applied: record.mods_applied,
            mechanism: record.mechanism,
            note: record.note,
            entry: Some(record.entry),
            retry: record.retry,
        },
        // A record that cannot be read is "the wrapper has not run this instance", not a guess.
        None => LastWrap::nothing_recorded(),
    }
}

/// What the last launch through `agora games wrap` did for an instance, and that run's log entry.
/// Steam throws the game's standard error away, so this is the only place the page can learn that a
/// launch had no mods and why. Empty off Linux, where the wrapper does not run.
#[tauri::command]
pub async fn games_instance_last_wrap(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<LastWrap, GamesError> {
    super::instances::blocking(move || Ok(last_wrap(&crate::core_context(&app)?, &instance_id)))
        .await
}

/// Nothing to read: Agora launches through Steam only on Linux, so the page shows no panel.
pub(super) fn no_steam_launch_options() -> SteamLaunchInfo {
    SteamLaunchInfo {
        supported: false,
        app_id: None,
        expected: agora_core::game_discovery::steam::WRAPPER_TEXT.to_string(),
        configured: None,
        wrapper_present: false,
        files: Vec::new(),
        problems: Vec::new(),
        sandbox_warning: None,
    }
}

/// What Steam's launch options say for an install or shortcut Steam knows, as the page reads it.
pub(super) fn steam_launch_info(
    status: &agora_core::game_discovery::steam::SteamLaunchStatus,
) -> SteamLaunchInfo {
    SteamLaunchInfo {
        supported: true,
        app_id: Some(status.app_id.clone()),
        expected: status.expected.clone(),
        configured: status.configured.clone(),
        wrapper_present: status.wrapper_present,
        files: status
            .files
            .iter()
            .map(|file| file.display().to_string())
            .collect(),
        problems: status.problems.clone(),
        sandbox_warning: status.sandbox_warning.clone(),
    }
}

pub(super) fn handoff(
    ctx: &Ctx,
    instance_id: &str,
    request: &super::instances::InstanceLaunchRequest,
) -> Result<Option<LaunchReply>, GamesError> {
    let alongside = request.alongside.unwrap_or(false);
    let skip_redirected = request.skip_redirected.unwrap_or(false);
    if request.via_launcher.unwrap_or(false) {
        let warning = game_wrap::launch_plugin_warning(ctx, instance_id).map_err(core_failed)?;
        game_wrap::arm_launcher_launch(
            ctx,
            instance_id,
            LaunchPlatform::Native,
            false,
            alongside,
            skip_redirected,
        )
        .map_err(handoff_error)?;
        return Ok(Some(handoff_launch_reply(
            format!(
                "{} {}",
                game_wrap::LAUNCHER_NEXT_STEP,
                game_wrap::LAUNCHER_UNTESTED
            ),
            warning.as_deref(),
        )));
    }
    match game_wrap::dispatch_launch(
        ctx,
        instance_id,
        LaunchPlatform::Native,
        false,
        request.without_mods.unwrap_or(false),
        alongside,
        skip_redirected,
    )
    .map_err(handoff_error)?
    {
        PlatformLaunch::Steam(status) => Ok(Some(steam_launch_reply(&status))),
        PlatformLaunch::Ordinary => Ok(None),
    }
}

fn handoff_error(error: game_wrap::WrapError) -> GamesError {
    if let game_wrap::WrapError::Instance(error) = error {
        return super::instances::map_error(error);
    }
    let reply = core_failed(&error);
    match error.code() {
        Some(code) => reply.with_core_code(code.as_str()),
        None => reply,
    }
}

/// A Steam hand-off is reported as a launch with a notice. The wrapper opened the session and
/// will diagnose it and put the player's files back when the game closes, so this side starts no
/// process and spawns no exit watch.
pub(super) fn steam_launch_reply(
    status: &agora_core::game_discovery::steam::SteamLaunchStatus,
) -> LaunchReply {
    if let Some(warning) = status.handoff_warning() {
        return handoff_launch_reply(warning.to_string(), None);
    }
    let mut notice = format!(
        "Steam was asked to start this game through the Agora wrapper (app {}).",
        status.app_id
    );
    if !status.wrapper_present {
        notice.push_str(&format!(
            " Set Steam's launch options to '{}' before the game starts.",
            status.expected
        ));
    }
    handoff_launch_reply(notice, status.plugin_warning.as_deref())
}

fn handoff_launch_reply(mut notice: String, warning: Option<&str>) -> LaunchReply {
    if let Some(warning) = warning {
        notice.push(' ');
        notice.push_str(warning);
    }
    LaunchReply {
        status: "launched",
        pid: None,
        deployment: None,
        notice: Some(notice),
        findings: Vec::new(),
        reason: None,
        next: None,
        before_launch: Vec::new(),
        before_launch_failure: None,
    }
}
