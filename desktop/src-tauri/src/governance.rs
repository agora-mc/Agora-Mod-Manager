//! Governance Tauri adapters, diagnostics, and authenticated item voting.
//!
//! Pure logic in `agora_core::governance`; this module adds read-only GitHub
//! API checks for diagnostics (checks 5-13 from the spec).
//!
//! # Network checks (read-only)
//! - `repository_metadata_readable` - GET /repos/:owner/:repo
//! - `issues_enabled` - check repo features from metadata
//! - `discussions_enabled` - check repo features from metadata
//! - `triage_category_exists` - GraphQL query for DiscussionCategory
//! - Required labels and Issue forms via read-only REST requests
//!
//! Diagnostics remain read-only. Item voting lives in
//! `agora_core::governance_vote`; it mutates only the authenticated user's
//! direct reaction on a registry-mapped voting issue.

use crate::error::LauncherResult;

use agora_core::governance::GovernanceService;
pub use agora_core::governance::{
    resolve_github_app_slug, resolve_governance_config as core_resolve_config,
    resolve_governance_environment, resolve_governance_repo,
    run_governance_diagnostics as core_sync_checks, DiagnosticCheck, DiagnosticStatus,
    GovernanceConfig, GovernanceEnvironment, GovernanceEvent, GovernanceSummary,
};
pub use agora_core::governance_vote::{ItemVote, ItemVoteState};
use agora_core::registry::RegistryService;
use tauri::AppHandle;

// --- Config ---

/// Return the resolved governance configuration.
pub fn get_governance_config(app: &AppHandle) -> GovernanceConfig {
    let ctx = match crate::core_context(app) {
        Ok(c) => c,
        Err(_) => return core_resolve_config(None, None),
    };
    let registry = RegistryService::new(ctx);
    let svc = GovernanceService::new(registry);
    svc.config()
}

// --- Summary (per-item) ---

/// Fetch the governance summary for a single item.
pub fn get_governance_summary(
    app: &AppHandle,
    item_id: &str,
) -> LauncherResult<Option<GovernanceSummary>> {
    let ctx = crate::core_context(app)?;
    let registry = RegistryService::new(ctx);
    let svc = GovernanceService::new(registry);
    svc.get_governance_summary(item_id)
}

/// Return the authenticated user's direct vote on an item's vote issue.
pub async fn get_item_vote(app: &AppHandle, item_id: String) -> LauncherResult<ItemVoteState> {
    let ctx = crate::core_context(app)?;
    agora_core::governance_vote::get_item_vote(&ctx, &item_id).await
}

/// Make the authenticated user's direct reaction match the requested vote.
pub async fn set_item_vote(
    app: &AppHandle,
    item_id: String,
    vote: Option<ItemVote>,
) -> LauncherResult<ItemVoteState> {
    let ctx = crate::core_context(app)?;
    agora_core::governance_vote::set_item_vote(&ctx, &item_id, vote).await
}

// --- Events ---

/// List governance events, optionally filtered by item_id.
pub fn list_governance_events(
    app: &AppHandle,
    item_id: Option<&str>,
) -> LauncherResult<Vec<GovernanceEvent>> {
    let ctx = crate::core_context(app)?;
    let registry = RegistryService::new(ctx);
    let svc = GovernanceService::new(registry);
    svc.list_governance_events(item_id, 100)
}

// --- Diagnostics (sync) ---

/// Run sync governance diagnostics (core checks only).
pub fn run_sync_diagnostics(app: &AppHandle) -> Vec<DiagnosticCheck> {
    let ctx = match crate::core_context(app) {
        Ok(ctx) => ctx,
        Err(_) => return Vec::new(),
    };
    let registry = RegistryService::new(ctx);
    let svc = GovernanceService::new(registry);
    svc.run_diagnostics()
}

// --- Diagnostics (async network checks) ---

/// Run async network-based diagnostic checks. The checks live in
/// `agora_core::governance`, shared with the CLI; this adapter only supplies
/// the core context. Without a context the checks cannot run, so they are
/// reported as unavailable rather than dropped.
pub async fn run_network_diagnostics(app: &AppHandle) -> Vec<DiagnosticCheck> {
    let ctx = match crate::core_context(app) {
        Ok(ctx) => ctx,
        Err(error) => {
            eprintln!("[governance] core context unavailable for network diagnostics: {error}");
            let has_token = agora_core::auth::get_valid_access_token().await.is_some();
            return agora_core::governance::network_checks_unavailable(has_token);
        }
    };
    agora_core::governance::run_network_diagnostics(&ctx).await
}

pub mod commands {
    use crate::error::{LauncherError, LauncherResult};
    use crate::governance::{
        DiagnosticCheck, GovernanceConfig, GovernanceEvent, GovernanceSummary, ItemVote,
        ItemVoteState,
    };
    use crate::state::LauncherState;

    /// Return the resolved governance configuration.
    #[tauri::command]
    pub async fn get_governance_config(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
    ) -> LauncherResult<GovernanceConfig> {
        Ok(crate::governance::get_governance_config(&app))
    }

    /// Fetch the governance summary for a single registry item.
    #[tauri::command]
    pub async fn get_governance_summary(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        item_id: String,
    ) -> LauncherResult<Option<GovernanceSummary>> {
        tokio::task::spawn_blocking(move || {
            crate::governance::get_governance_summary(&app, &item_id)
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_GOVERNANCE_QUERY".to_string(),
            message: "Governance summary query failed.".to_string(),
        })?
    }

    /// Return the signed-in user's vote on an item's GitHub vote issue.
    #[tauri::command]
    pub async fn get_item_vote(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        item_id: String,
    ) -> LauncherResult<ItemVoteState> {
        crate::governance::get_item_vote(&app, item_id).await
    }

    /// Set, switch, or retract the signed-in user's item vote.
    #[tauri::command]
    pub async fn set_item_vote(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        item_id: String,
        vote: Option<ItemVote>,
    ) -> LauncherResult<ItemVoteState> {
        crate::governance::set_item_vote(&app, item_id, vote).await
    }

    /// List governance events, optionally filtered by item_id.
    #[tauri::command]
    pub async fn list_governance_events(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        item_id: Option<String>,
    ) -> LauncherResult<Vec<GovernanceEvent>> {
        tokio::task::spawn_blocking(move || {
            crate::governance::list_governance_events(&app, item_id.as_deref())
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_GOVERNANCE_QUERY".to_string(),
            message: "Governance events query failed.".to_string(),
        })?
    }

    /// Run read-only governance diagnostics combining sync + async checks.
    ///
    /// 1. Spawn_blocking for sync checks (oauth, token, repo, schema tables, parses).
    /// 2. Await async network checks (repo metadata, issues, discussions, labels).
    /// 3. Merge and return all `Vec<DiagnosticCheck>`.
    #[tauri::command]
    pub async fn run_governance_diagnostics(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
    ) -> LauncherResult<Vec<DiagnosticCheck>> {
        let sync_app = app.clone();
        let mut sync_checks: Vec<DiagnosticCheck> =
            tokio::task::spawn_blocking(move || crate::governance::run_sync_diagnostics(&sync_app))
                .await
                .map_err(|_| LauncherError::Generic {
                    code: "ERR_GOVERNANCE_DIAGNOSTICS".to_string(),
                    message: "Governance sync diagnostics task failed.".to_string(),
                })?;

        let net_checks = crate::governance::run_network_diagnostics(&app).await;

        sync_checks.extend(net_checks);
        Ok(sync_checks)
    }
}

#[cfg(test)]
mod http_policy_tests {
    #[test]
    fn governance_does_not_construct_or_use_a_raw_http_client() {
        // This guards the architectural rule that governance requests must go
        // through agora_core's checked HTTP helpers, rather than testing HTTP
        // behavior itself.
        let source = include_str!("governance.rs");
        let reqwest_client = ["reqwest", "::Client"].concat();
        assert!(!source.contains(&reqwest_client));
        assert!(!source.contains(&["reqwest", "::Client", "::builder"].concat()));
        assert!(!source.contains(&["reqwest", "::Client", "::new"].concat()));
        let bypass_client = ["github", "_client", "()"].concat();
        assert!(!source.contains(&bypass_client));
        for method in ["get", "post"] {
            assert!(!source.contains(&format!(".{method}(")));
        }
    }
}
