//! The way out of a failure, in the CLI's own words.
//!
//! Core's messages say what happened and name no command: the desktop app shows the same words and
//! has no command line, so a command there is noise. A command belongs to a frontend that has one.
//! This module is the CLI's copy, keyed on core's typed [`ErrorCode`]s and error variants rather
//! than on their text, so rewording a message cannot silently drop the way out, and every line
//! here is printed *under* the message it explains, never inside it.

use agora_core::error_code::ErrorCode;

/// The command that gets past a failure, for the instance this command was asked about.
pub(crate) fn for_code(code: ErrorCode, instance: &str) -> Option<String> {
    match code {
        // The CLI runs the sign-in flow itself; the desktop opens its own sign-in.
        ErrorCode::MsaAuthRequired => {
            Some("Run `agora auth login` and complete Microsoft authorization.".to_string())
        }
        // Core could not verify whether the game stopped, and cannot clear that record on its own.
        ErrorCode::InstanceLaunchIndeterminate => Some(format!(
            "Once the game has closed, run `agora instance clear-launch {instance}` to clear the \
             launch state."
        )),
        // A launch was recorded without a process to stop: the record still has to be cleared.
        ErrorCode::GameIdentityUnknown => Some(format!(
            "Once the game has closed, run `agora instance clear-launch {instance}` to clear the \
             launch state."
        )),
        // A change Agora could not finish or undo is kept, and the instance stays usable without it.
        ErrorCode::InstanceNeedsAttention => Some(format!(
            "Run `agora instance recover {instance} --keep-aside --yes` to keep Agora's files \
             aside and use the instance as it stands."
        )),
        _ => None,
    }
}

/// The two ways past a Steam that runs games in a sandbox Agora cannot reach, which the launcher
/// command offers as flags. Core says what the sandbox is; the flags are this command's.
pub(crate) fn steam_sandbox(instance: &str) -> String {
    format!(
        "Run `agora games instance launch {instance} --via-launcher` to start the game through \
         your own Wine or Proton launcher, or `agora games instance launch {instance} \
         --without-mods` to start it without your mods."
    )
}

/// The command that puts back a folder a tool's swap kept in place, once nothing is running.
pub(crate) const TOOL_SWAP_RESTORE: &str =
    "Run `agora games tools-swap restore` once no tool is running; it says what to check by hand.";

/// The command that rebuilds a tool's output for this instance.
pub(crate) fn rebuild_tool_output(instance: &str, tool: &str) -> String {
    format!("Run `agora games instance tools run {instance} {tool}` to rebuild it.")
}

/// The command that puts back a missing generated layer a deployment refused for, when that is
/// why it refused.
pub(crate) fn deploy_missing_output(
    instance: &str,
    error: &agora_core::game_deploy::DeployError,
) -> Option<String> {
    match error {
        agora_core::game_deploy::DeployError::GeneratedLayerMissing { tool, .. } => {
            Some(rebuild_tool_output(instance, tool))
        }
        _ => None,
    }
}

/// [`deploy_missing_output`] for an instance failure, which wraps a deployment's own.
pub(crate) fn instance_way_out(
    instance: &str,
    error: &agora_core::game_instance::InstanceError,
) -> Option<String> {
    match error {
        agora_core::game_instance::InstanceError::Deploy(error) => {
            deploy_missing_output(instance, error)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Core's message names no command, because the desktop shows the same words; the CLI adds its
    /// own line, with the instance this run was asked about.
    #[test]
    fn an_unfinished_launch_is_followed_by_the_command_that_clears_it() {
        assert_eq!(
            for_code(ErrorCode::InstanceLaunchIndeterminate, "survival").as_deref(),
            Some(
                "Once the game has closed, run `agora instance clear-launch survival` to clear the \
                 launch state."
            )
        );
    }

    /// Each code the CLI can act on has its command, and nothing else does.
    #[test]
    fn the_codes_the_cli_can_fix_name_their_commands() {
        assert_eq!(
            for_code(ErrorCode::MsaAuthRequired, "survival").as_deref(),
            Some("Run `agora auth login` and complete Microsoft authorization.")
        );
        assert_eq!(
            for_code(ErrorCode::InstanceNeedsAttention, "survival").as_deref(),
            Some(
                "Run `agora instance recover survival --keep-aside --yes` to keep Agora's files \
                 aside and use the instance as it stands."
            )
        );
        // A launch recorded without a process to stop is cleared the same way.
        assert_eq!(
            for_code(ErrorCode::GameIdentityUnknown, "survival").as_deref(),
            Some(
                "Once the game has closed, run `agora instance clear-launch survival` to clear the \
                 launch state."
            )
        );
        // A code this frontend has no command for explains itself and nothing more.
        assert_eq!(for_code(ErrorCode::InstanceRunning, "survival"), None);
        assert_eq!(for_code(ErrorCode::NetworkOffline, "survival"), None);
    }

    /// A deployment that refused because a tool's output is gone names the command that rebuilds
    /// it, with the instance this command was asked about.
    #[test]
    fn a_missing_generated_layer_names_the_rebuild_command() {
        let missing = agora_core::game_deploy::DeployError::GeneratedLayerMissing {
            tool: "nemesis".into(),
            generation: "gen-1".into(),
            path: std::path::PathBuf::from("data/tools/nemesis/gen-1"),
        };
        assert_eq!(
            deploy_missing_output("skyrim", &missing).as_deref(),
            Some("Run `agora games instance tools run skyrim nemesis` to rebuild it.")
        );
        // Core's own account says what happened, without the desktop's Tools tab or the CLI's
        // command: both frontends show it and each adds its own.
        let message = missing.to_string();
        assert!(!message.contains("agora "), "{message}");
        assert!(!message.contains("Tools tab"), "{message}");
    }

    /// The Steam refusal names both flags of the command it came from.
    #[test]
    fn a_sandboxed_steam_names_the_flags_that_get_past_it() {
        let line = steam_sandbox("skyrim-se");
        assert!(line.contains("--via-launcher"), "{line}");
        assert!(line.contains("--without-mods"), "{line}");
        assert!(
            line.contains("agora games instance launch skyrim-se"),
            "{line}"
        );
    }
}
