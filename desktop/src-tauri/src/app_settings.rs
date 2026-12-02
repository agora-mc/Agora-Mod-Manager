use crate::error::{LauncherError, LauncherResult};
use crate::paths;
use crate::state::LauncherState;

#[derive(serde::Serialize)]
pub struct ProxyView {
    pub setting: agora_core::http_client::ProxySetting,
    /// Whether a password is stored; the password itself never leaves core.
    pub password_stored: bool,
}

/// The saved proxy choice. It is in effect only after a restart.
#[tauri::command]
pub async fn get_proxy_setting(app: tauri::AppHandle) -> LauncherResult<ProxyView> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        let conn = ctx.db().map_err(|e| LauncherError::Generic {
            code: "ERR_LOCAL_STATE_FAILED".into(),
            message: e.to_string(),
        })?;
        Ok(ProxyView {
            setting: agora_core::http_client::saved_proxy(&conn),
            password_stored: agora_core::http_client::proxy_password_stored(),
        })
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Save the proxy choice. `password`: `None` keeps the stored one, `""` removes it.
#[tauri::command]
pub async fn set_proxy_setting(
    app: tauri::AppHandle,
    setting: agora_core::http_client::ProxySetting,
    password: Option<String>,
) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        let conn = ctx.db().map_err(|e| LauncherError::Generic {
            code: "ERR_LOCAL_STATE_FAILED".into(),
            message: e.to_string(),
        })?;
        agora_core::http_client::save_proxy(&conn, &setting, password.as_deref())
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Read a JSON-encoded setting from `local_state.db`.
#[tauri::command]
pub async fn get_setting(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    key: String,
) -> LauncherResult<Option<serde_json::Value>> {
    tokio::task::spawn_blocking(move || {
        let ctx = crate::core_context(&app)?;
        let svc = agora_core::settings::SettingsService::new(ctx);
        svc.get(&key)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Upsert a JSON-encoded setting into `local_state.db`.
///
/// The key must be declared in core's typed registry. An undeclared key is a
/// bug in the UI, not permission to create a setting nothing will read.
#[tauri::command]
pub async fn set_setting(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    key: String,
    value: serde_json::Value,
) -> LauncherResult<()> {
    tokio::task::spawn_blocking(move || {
        let ctx = crate::core_context(&app)?;
        write_setting(&ctx, &key, &value)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// The body of the `set_setting` command, kept separate so the refusal is
/// testable without a Tauri runtime.
fn write_setting(
    ctx: &agora_core::ctx::Ctx,
    key: &str,
    value: &serde_json::Value,
) -> LauncherResult<()> {
    agora_core::settings::SettingsService::new(ctx.clone())
        .set_registered(key, value)
        .map(|_| ())
}

#[cfg(test)]
mod setting_command_tests {
    use super::write_setting;
    use agora_core::ctx::Ctx;

    fn test_ctx() -> (Ctx, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "agora-desktop-setting-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let ctx = Ctx::for_testing(root.clone());
        agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        (ctx, root)
    }

    #[test]
    fn the_desktop_command_refuses_an_undeclared_key_and_names_it() {
        let (ctx, root) = test_ctx();
        let error = write_setting(&ctx, "agora_never_declared", &serde_json::json!(true))
            .expect_err("an undeclared key must be refused");
        assert_eq!(error.code(), "ERR_SETTING_UNKNOWN");
        assert!(
            error.to_string().contains("agora_never_declared"),
            "the refusal must name the key: {error}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_desktop_command_stores_a_declared_key() {
        let (ctx, root) = test_ctx();
        write_setting(&ctx, "allow_unverified_packs", &serde_json::json!(true))
            .expect("a declared key is stored");
        let value = agora_core::settings::SettingsService::new(ctx)
            .get("allow_unverified_packs")
            .unwrap();
        assert_eq!(value, Some(serde_json::json!(true)));
        let _ = std::fs::remove_dir_all(root);
    }
}

/// Read the Windows personalization accent color. Returns HSL string or null.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_accent_abgr_to_hsl(val: u32) -> String {
    // DWM stores AccentColor as ABGR, despite reg.exe displaying the value as
    // one hexadecimal DWORD.
    let r = (val & 0xFF) as f64;
    let g = ((val >> 8) & 0xFF) as f64;
    let b = ((val >> 16) & 0xFF) as f64;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 510.0;
    let s = if max == min {
        0.0
    } else {
        (max - min)
            / if l > 0.5 {
                510.0 - max - min
            } else {
                max + min
            }
    };
    let h = if max == min {
        0.0
    } else if max == r {
        60.0 * ((g - b) / (max - min))
    } else if max == g {
        60.0 * (2.0 + (b - r) / (max - min))
    } else {
        60.0 * (4.0 + (r - g) / (max - min))
    };
    let normalized_h = if h < 0.0 { h + 360.0 } else { h };
    format!(
        "hsl({:.0} {:.0}% {:.0}%)",
        normalized_h,
        s * 100.0,
        l * 100.0
    )
}

#[tauri::command]
pub fn get_windows_accent_color() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        use std::process::Command;
        let output = Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\DWM",
                "/v",
                "AccentColor",
            ])
            .output()
            .ok()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(line) = stdout.lines().find(|l| l.contains("AccentColor")) {
            if let Some(val_str) = line.split_whitespace().last() {
                if let Ok(val) = u32::from_str_radix(val_str.trim_start_matches("0x"), 16) {
                    return Some(windows_accent_abgr_to_hsl(val));
                }
            }
        }
        None
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

#[cfg(test)]
mod windows_accent_tests {
    use super::windows_accent_abgr_to_hsl;

    #[test]
    fn decodes_dwm_abgr_without_swapping_red_and_blue() {
        assert_eq!(windows_accent_abgr_to_hsl(0xff1a24e2), "hsl(3 79% 49%)");
        assert_eq!(windows_accent_abgr_to_hsl(0xffff0000), "hsl(240 100% 50%)");
    }
}

// ---------------------------------------------------------------------------
// Controller / handheld mode
// ---------------------------------------------------------------------------

/// Resolve an instance id to its manifest, rejecting ids that do not survive
/// sanitization.
fn manifest_for_instance(
    app: &tauri::AppHandle,
    instance_id: &str,
) -> LauncherResult<agora_core::models::InstanceManifest> {
    let sanitized = paths::sanitize_id(instance_id);
    if sanitized.is_empty() || sanitized != instance_id {
        return Err(LauncherError::Generic {
            code: "ERR_INVALID_INSTANCE".into(),
            message: "The instance ID is invalid.".into(),
        });
    }
    let manifest_path = paths::instance_manifest_path(app, &sanitized)
        .map_err(|_| LauncherError::LocalStateFailed)?;
    agora_core::helpers::read_manifest(&manifest_path).map_err(|_| LauncherError::LocalStateFailed)
}

/// Decide whether to offer Controlify for an instance.
///
/// Called when a launch is about to start with a gamepad connected. Always
/// returns a decision rather than an option, so the UI can explain *why* it is
/// staying quiet instead of the offer silently never appearing.
#[tauri::command]
pub async fn evaluate_controlify_offer(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<agora_game_minecraft::controller_service::ControlifyOffer> {
    tokio::task::spawn_blocking(move || {
        let manifest = manifest_for_instance(&app, &instance_id)?;
        let ctx = crate::core_context(&app)?;
        let settings = agora_core::settings::SettingsService::new(ctx);
        let declined =
            agora_game_minecraft::controller_service::controlify_declined_instances(&settings)
                .contains(&manifest.instance_id);
        Ok(
            agora_game_minecraft::controller_service::evaluate_controlify_offer(
                &manifest, declined,
            ),
        )
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Remember that the user declined the Controlify offer for an instance.
#[tauri::command]
pub async fn decline_controlify_offer(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<()> {
    tokio::task::spawn_blocking(move || {
        let manifest = manifest_for_instance(&app, &instance_id)?;
        let ctx = crate::core_context(&app)?;
        let settings = agora_core::settings::SettingsService::new(ctx);
        agora_game_minecraft::controller_service::decline_controlify_for(
            &settings,
            &manifest.instance_id,
        )
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Forget a previous decline so the offer can be made again.
#[tauri::command]
pub async fn reset_controlify_offer(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<()> {
    tokio::task::spawn_blocking(move || {
        let manifest = manifest_for_instance(&app, &instance_id)?;
        let ctx = crate::core_context(&app)?;
        let settings = agora_core::settings::SettingsService::new(ctx);
        agora_game_minecraft::controller_service::reset_controlify_decline(
            &settings,
            &manifest.instance_id,
        )
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}
