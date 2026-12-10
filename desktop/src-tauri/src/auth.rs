use crate::error::{LauncherError, LauncherResult};

pub use agora_core::auth::{
    get_github_user, poll_device_flow, start_device_flow, DeviceFlowResponse, GitHubTokenBundle,
    GithubProfile, AGORA_OAUTH_CLIENT_ID,
};

pub fn log_line(line: &str) {
    eprintln!("[auth] {line}");
}

pub fn store_token(_app: &tauri::AppHandle, token: &str) -> LauncherResult<()> {
    agora_core::auth::store_token(token)
}

pub fn store_token_bundle(
    _app: &tauri::AppHandle,
    bundle: &GitHubTokenBundle,
) -> LauncherResult<()> {
    agora_core::auth::store_token_bundle(bundle)
}

pub fn get_token<R: tauri::Runtime>(_app: &tauri::AppHandle<R>) -> Option<String> {
    agora_core::auth::get_token()
}

pub async fn get_valid_access_token<R: tauri::Runtime>(
    _app: &tauri::AppHandle<R>,
) -> Option<String> {
    agora_core::auth::get_valid_access_token().await
}

pub fn clear_token<R: tauri::Runtime>(_app: &tauri::AppHandle<R>) -> Result<(), String> {
    agora_core::auth::clear_token()
}

pub fn is_authenticated<R: tauri::Runtime>(_app: &tauri::AppHandle<R>) -> bool {
    agora_core::auth::is_authenticated()
}

/// Fetch the GitHub profile for the stored token. If the token has expired
/// (GitHub returns 401), attempt a refresh before clearing.
pub async fn get_validated_github_profile<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> LauncherResult<GithubProfile> {
    let token = get_valid_access_token(app)
        .await
        .ok_or(LauncherError::AuthRequired)?;
    match get_github_user(&token).await {
        Ok(profile) => Ok(profile),
        Err(LauncherError::AuthExpired) => {
            if agora_core::auth::try_refresh_after_401_with_token(&token)
                .await
                .is_ok()
            {
                if let Some(new_token) = get_valid_access_token(app).await {
                    return match get_github_user(&new_token).await {
                        Ok(profile) => Ok(profile),
                        Err(LauncherError::AuthExpired) => {
                            let _ = clear_token(app);
                            Err(LauncherError::AuthExpired)
                        }
                        Err(e) => Err(e),
                    };
                }
            }
            let _ = clear_token(app);
            Err(LauncherError::AuthExpired)
        }
        Err(e) => Err(e),
    }
}

/// Safe account metadata that may cross the Tauri command boundary. OAuth and
/// Minecraft bearer tokens remain backend-only in `MsaCredentials`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MsaAccountStatus {
    pub username: String,
    pub uuid: String,
    pub expires: String,
    /// The stored session predates Agora's own Microsoft application and can
    /// only be restored by signing in once more.
    pub needs_reauth: bool,
    /// Explanation to show when `needs_reauth` is set.
    pub reauth_message: Option<String>,
}

/// What the user needs to see to complete a device-code sign-in. The device
/// code itself is deliberately absent — it stays in the Rust backend.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MsaLoginPrompt {
    pub user_code: String,
    pub verification_uri: String,
    pub expires_at: String,
    pub interval_secs: u64,
}

/// Where each credential is actually stored, so Settings can warn when the
/// degraded encrypted-file fallback is in use rather than the OS keyring.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CredentialStorageStatus {
    pub microsoft: agora_core::auth::CredentialBackend,
    pub github: agora_core::auth::CredentialBackend,
}

impl From<&agora_game_minecraft::msa::MsaCredentials> for MsaAccountStatus {
    fn from(credentials: &agora_game_minecraft::msa::MsaCredentials) -> Self {
        Self {
            username: credentials.username.clone(),
            uuid: credentials.uuid.clone(),
            expires: credentials.expires.to_rfc3339(),
            needs_reauth: credentials.needs_reauth(),
            reauth_message: credentials
                .needs_reauth()
                .then(|| agora_game_minecraft::msa::LEGACY_CREDENTIALS_MESSAGE.to_string()),
        }
    }
}

/// Begin the GitHub OAuth Device Flow and return the code the user must enter.
#[tauri::command]
pub async fn github_login() -> LauncherResult<DeviceFlowResponse> {
    start_device_flow().await
}

/// Poll the GitHub token endpoint until the user authorizes the device.
/// Returns true if the token was obtained and stored; false if still pending.
#[tauri::command]
pub async fn github_login_poll(
    app: tauri::AppHandle,
    device_code: String,
    interval: u64,
) -> LauncherResult<bool> {
    log_line(&format!(
        "github_login_poll command ENTERED device_code_len={} interval={}",
        device_code.len(),
        interval
    ));
    let bundle = poll_device_flow(device_code, interval).await?;
    if let Some(b) = bundle {
        store_token_bundle(&app, &b)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Sign out by deleting any stored GitHub token.
#[tauri::command]
pub async fn github_logout(app: tauri::AppHandle) -> Result<(), String> {
    clear_token(&app)
}

/// Whether a GitHub token is currently stored.
#[tauri::command]
pub async fn get_auth_status(app: tauri::AppHandle) -> bool {
    is_authenticated(&app)
}

/// Fetch the authenticated user's GitHub profile, if signed in.
/// Stale tokens are automatically cleared from storage on AuthExpired.
#[tauri::command]
pub async fn get_github_profile(app: tauri::AppHandle) -> LauncherResult<Option<GithubProfile>> {
    match get_validated_github_profile(&app).await {
        Ok(p) => Ok(Some(p)),
        Err(LauncherError::AuthExpired) => {
            // Token was cleared in get_validated_github_profile.
            // Propagate so the frontend can show the sign-in prompt.
            Err(LauncherError::AuthExpired)
        }
        Err(_) => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Phase 5: MSA auth
// ---------------------------------------------------------------------------

/// Start a Microsoft device-code sign-in.
///
/// Returns only what the user must see: the code to type and where to type it.
/// The device code and every token stay in the Rust backend — the frontend
/// never holds a bearer credential.
#[tauri::command]
pub async fn msa_begin_login(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::state::LauncherState>,
) -> LauncherResult<MsaLoginPrompt> {
    let ctx = crate::core_context(&app)?;
    let flow = agora_game_minecraft::msa::begin_login(&ctx).await?;

    let prompt = MsaLoginPrompt {
        user_code: flow.user_code.clone(),
        verification_uri: flow.verification_uri.clone(),
        expires_at: flow.expires_at.to_rfc3339(),
        interval_secs: flow.interval_secs,
    };

    {
        let mut guard = state.lock().await;
        // A previous attempt still polling would keep consuming its code.
        if let Some(previous) = guard.login_cancel.take() {
            previous.cancel();
        }
        guard.login_flow = Some(flow);
        guard.login_cancel = Some(agora_game_minecraft::msa::MsaLoginCancel::new());
    }

    Ok(prompt)
}

/// Open the pending sign-in's verification page in the system browser.
///
/// The URL comes from the stored flow rather than from the frontend, so no
/// caller-supplied string reaches the shell.
#[tauri::command]
pub async fn msa_open_verification_url(
    state: tauri::State<'_, crate::state::LauncherState>,
) -> LauncherResult<()> {
    let url = {
        let guard = state.lock().await;
        guard
            .login_flow
            .as_ref()
            .map(|flow| flow.verification_uri.clone())
            .ok_or_else(|| LauncherError::Generic {
                code: "ERR_MSA_NO_PENDING_LOGIN".into(),
                message: "There is no sign-in waiting to be completed.".into(),
            })?
    };

    let parsed = reqwest::Url::parse(&url).map_err(|_| LauncherError::Generic {
        code: "ERR_MSA_VERIFICATION_URL".into(),
        message: "Microsoft returned an invalid sign-in URL.".into(),
    })?;
    if parsed.scheme() != "https" {
        return Err(LauncherError::Generic {
            code: "ERR_MSA_VERIFICATION_URL".into(),
            message: "Microsoft returned a sign-in URL that is not https.".into(),
        });
    }
    crate::commands::open_url_in_browser(parsed.as_str()).map_err(|message| {
        LauncherError::Generic {
            code: "ERR_MSA_OPEN_BROWSER".into(),
            message,
        }
    })
}

/// Poll until the pending sign-in completes, is declined, expires, or is
/// cancelled. Runs on its own task, so the UI stays responsive while waiting.
#[tauri::command]
pub async fn msa_complete_login(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::state::LauncherState>,
) -> LauncherResult<MsaAccountStatus> {
    let ctx = crate::core_context(&app)?;

    // Clone the flow out rather than polling under the state lock, which would
    // block every other command for the whole sign-in.
    let (flow, cancel) = {
        let guard = state.lock().await;
        match (guard.login_flow.clone(), guard.login_cancel.clone()) {
            (Some(flow), Some(cancel)) => (flow, cancel),
            _ => {
                return Err(LauncherError::Generic {
                    code: "ERR_MSA_NO_PENDING_LOGIN".into(),
                    message: "Start the Microsoft sign-in again — the pending request is gone."
                        .into(),
                })
            }
        }
    };

    let result = agora_game_minecraft::msa::poll_login(&ctx, &flow, &cancel).await;

    {
        // Only clear the slot if it still holds *this* attempt: a second
        // sign-in started while this one was polling owns the state now.
        let mut guard = state.lock().await;
        let still_ours = guard
            .login_cancel
            .as_ref()
            .is_some_and(|current| current.is_same(&cancel));
        if still_ours {
            guard.login_flow = None;
            guard.login_cancel = None;
        }
    }

    Ok(MsaAccountStatus::from(&result?))
}

/// Cancel the sign-in that is currently being polled.
#[tauri::command]
pub async fn msa_cancel_login(
    state: tauri::State<'_, crate::state::LauncherState>,
) -> LauncherResult<()> {
    let mut guard = state.lock().await;
    if let Some(cancel) = guard.login_cancel.take() {
        cancel.cancel();
    }
    guard.login_flow = None;
    Ok(())
}

/// Return the current MSA login status, or None if not authenticated.
#[tauri::command]
pub async fn msa_get_status(
    _app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
) -> LauncherResult<Option<MsaAccountStatus>> {
    Ok(agora_game_minecraft::msa::load_credentials()?
        .as_ref()
        .map(MsaAccountStatus::from))
}

/// Report which backend holds each stored credential.
///
/// MASTER_SPEC 7.5.2 requires Settings to warn the user when credentials fall
/// back to local file encryption because no OS keyring was available.
#[tauri::command]
pub async fn credential_storage_status(
    _app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
) -> LauncherResult<CredentialStorageStatus> {
    Ok(CredentialStorageStatus {
        microsoft: agora_game_minecraft::msa::credentials_backend(),
        github: agora_core::auth::github_credential_backend(),
    })
}

/// Whether the saved account list needs repair, and what to tell the user.
#[tauri::command]
pub async fn msa_account_store_status(
) -> LauncherResult<agora_game_minecraft::msa::AccountStoreStatus> {
    tokio::task::spawn_blocking(agora_game_minecraft::msa::account_store_status)
        .await
        .map_err(|_| LauncherError::LocalStateFailed)
}

/// Rebuild the saved account list from the accounts still readable.
#[tauri::command]
pub async fn msa_repair_accounts() -> LauncherResult<agora_game_minecraft::msa::AccountRepairReport>
{
    tokio::task::spawn_blocking(agora_game_minecraft::msa::repair_account_store)
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Refresh expired MSA credentials.
#[tauri::command]
pub async fn msa_refresh(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
) -> LauncherResult<MsaAccountStatus> {
    let creds =
        agora_game_minecraft::msa::load_credentials()?.ok_or_else(|| LauncherError::Generic {
            code: "ERR_MSA_NOT_AUTHENTICATED".into(),
            message: "Not signed in. Sign in with your Microsoft account first.".into(),
        })?;
    let ctx = crate::core_context(&app)?;
    let refreshed = agora_game_minecraft::msa::refresh_credentials(&ctx, &creds).await?;
    Ok(MsaAccountStatus::from(&refreshed))
}

/// Sign the active account out. Another signed-in account, if any, becomes
/// active in its place.
#[tauri::command]
pub async fn msa_logout(
    _app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
) -> LauncherResult<()> {
    agora_game_minecraft::msa::sign_out_active().map(|_| ())
}

/// Every Microsoft account signed in to Agora, the active one first.
#[tauri::command]
pub async fn msa_list_accounts() -> LauncherResult<Vec<agora_game_minecraft::msa::MsaAccountSummary>>
{
    tokio::task::spawn_blocking(agora_game_minecraft::msa::list_accounts)
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Make another signed-in account the one direct launch uses.
#[tauri::command]
pub async fn msa_switch_account(
    uuid: String,
) -> LauncherResult<agora_game_minecraft::msa::MsaAccountSummary> {
    tokio::task::spawn_blocking(move || agora_game_minecraft::msa::switch_account(&uuid))
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Forget one signed-in account.
#[tauri::command]
pub async fn msa_remove_account(uuid: String) -> LauncherResult<()> {
    tokio::task::spawn_blocking(move || agora_game_minecraft::msa::remove_account(&uuid))
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
}
