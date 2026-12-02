use crate::error::{LauncherError, LauncherResult};
use crate::state::LauncherState;

/// Collect the instance's recent crash evidence and the engine answer's ranked suspects for the
/// interactive crash board. The diagnosis itself comes from the stored session answer; this command
/// adds nothing of its own.
#[tauri::command]
pub async fn investigate_instance_evidence(
    app: tauri::AppHandle,
    instance_id: String,
) -> LauncherResult<agora_core::crash_service::CrashInvestigation> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        let host: std::sync::Arc<dyn agora_plugin_api::host::ScriptHost> =
            std::sync::Arc::new(agora_plugin_host::QuickJsHost::new());
        let installed = agora_core::crash_live::load_installed_packs(&ctx, host.clone())?;
        let built_in = agora_game_minecraft::crash::built_in_packs();
        let instances = agora_game_minecraft::installed_content::MinecraftInstanceProvider;
        let window = agora_core::crash_live::investigation_window(&ctx, &instance_id);
        let session = agora_core::crash_engine::evidence::CrashSession {
            session_id: format!("investigate-{instance_id}"),
            pid: None,
            working_dir: None,
            window,
        };
        // The same pack-source search the live diagnosis runs, so a game instance's declared
        // logs are found without naming them.
        let found = agora_core::crash_live::collect_instance_evidence(
            &ctx,
            &instance_id,
            &agora_core::crash_live::LivePacks {
                packs: &installed.packs,
                built_in: &built_in,
                host: host.as_ref(),
                instances: Some(&instances),
            },
            &session,
            &[],
        )
        .map_err(|message| LauncherError::Generic {
            code: "ERR_CRASH_EVIDENCE".into(),
            message,
        })?;
        let evidence = found.collected();
        let answer = latest_analyzed_answer(&ctx, &instance_id)?;
        let conn = ctx.db().map_err(|error| LauncherError::Generic {
            code: "ERR_LOCAL_STATE_FAILED".into(),
            message: error.to_string(),
        })?;
        let session_verdict = agora_core::session_ledger::list(&conn, &instance_id, 1)
            .map_err(|error| LauncherError::Generic {
                code: "ERR_SESSION_LEDGER".into(),
                message: error.to_string(),
            })?
            .into_iter()
            .next()
            .and_then(|record| record.verdict);
        let verdict = session_verdict.or_else(|| answer.as_ref().map(|answer| answer.verdict));
        let view = crash_instance_view(&ctx, &instance_id)?;
        let suspects = answer
            .as_ref()
            .map(|answer| agora_core::crash_live::suspects_for_test(answer, view.as_ref()))
            .unwrap_or_default();
        Ok(agora_core::crash_service::CrashInvestigation {
            failure_category: evidence.failure_category.clone(),
            evidence,
            suspects,
            verdict,
        })
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Suspects for the test-it flow, from the engine answer stored for the instance's newest crash.
/// The stored answer is the diagnosis; this command only turns its candidates into the shape the
/// experiment flow uses. A framework, a hook framework or anything that is not an installed item
/// is never among them.
#[tauri::command]
pub async fn investigate_crash(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<agora_core::crash_service::InvestigationResult> {
    tokio::task::spawn_blocking(move || {
        let ctx = crate::core_context(&app)?;
        let some_answer = latest_analyzed_answer(&ctx, &instance_id)?;
        let Some(answer) = some_answer else {
            return Ok(agora_core::crash_service::InvestigationResult {
                suspects: Vec::new(),
                suggested_action: agora_core::crash_service::SuggestedAction::NoSuspects,
                ruled_out: Vec::new(),
            });
        };
        let view = crash_instance_view(&ctx, &instance_id)?;
        let suspects = agora_core::crash_live::suspects_for_test(&answer, view.as_ref());
        let suggested_action = suspects.first().map_or(
            agora_core::crash_service::SuggestedAction::NoSuspects,
            |next| agora_core::crash_service::SuggestedAction::GuidedDisable {
                next_suspect: next.clone(),
            },
        );
        Ok(agora_core::crash_service::InvestigationResult {
            suspects,
            suggested_action,
            ruled_out: Vec::new(),
        })
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Temporarily disable a mod by renaming it to `<filename>.disabled`.
#[tauri::command]
pub async fn disable_mod_for_test(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    filename: String,
) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        let svc = agora_core::crash_service::CrashService::new(ctx);
        svc.disable_mod(&instance_id, &filename)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Re-enable a previously disabled mod (rename back).
#[tauri::command]
pub async fn enable_mod_for_test(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    filename: String,
) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        let svc = agora_core::crash_service::CrashService::new(ctx);
        svc.enable_mod(&instance_id, &filename)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Confirm that a mod was the cause of a crash. The record is keyed by the crash bucket and the
/// engine's owner key, so a later diagnosis of the same bucket gets a boost-only local-memory clue.
#[tauri::command]
pub async fn confirm_crash_fix(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    bucket: String,
    owner_key: String,
) -> LauncherResult<()> {
    tokio::task::spawn_blocking(move || {
        let ctx = crate::core_context(&app)?;
        let conn = ctx.db().map_err(|error| LauncherError::Generic {
            code: "ERR_LOCAL_STATE_FAILED".into(),
            message: error.to_string(),
        })?;
        agora_core::db::increment_confirmation(&conn, &bucket, &owner_key).map_err(|error| {
            LauncherError::Generic {
                code: "ERR_LOCAL_STATE_FAILED".into(),
                message: error.to_string(),
            }
        })
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Report that the crash persists after disabling a suspect. The newest stored answer already
/// ranks what remains; the ruled-out candidate is filtered out so the next experiment is about a
/// different item.
#[tauri::command]
pub async fn report_still_crashing(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    ruled_out_owner_key: String,
) -> LauncherResult<agora_core::crash_service::InvestigationResult> {
    tokio::task::spawn_blocking(move || {
        let ctx = crate::core_context(&app)?;
        agora_core::crash_live::report_still_crashing(
            &ctx,
            &instance_id,
            &ruled_out_owner_key,
            Some(&agora_game_minecraft::installed_content::MinecraftInstanceProvider),
        )
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// The file an engine candidate provides, so the experiment flow can disable it. The owner key
/// must be one the answer named; a key the view cannot list is an error, never a silent no-op.
#[tauri::command]
pub async fn resolve_crash_suspect_file(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    owner_key: String,
) -> LauncherResult<String> {
    tokio::task::spawn_blocking(move || {
        let ctx = crate::core_context(&app)?;
        agora_core::crash_live::resolve_suspect_file(
            &ctx,
            &instance_id,
            &owner_key,
            Some(&agora_game_minecraft::installed_content::MinecraftInstanceProvider),
        )
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

fn latest_analyzed_answer(
    ctx: &agora_core::ctx::Ctx,
    instance_id: &str,
) -> LauncherResult<Option<agora_game_api::crash::CrashAnswer>> {
    agora_core::crash_live::latest_analyzed_answer(ctx, instance_id)
}

fn crash_instance_view(
    ctx: &agora_core::ctx::Ctx,
    instance_id: &str,
) -> LauncherResult<Option<agora_core::crash_engine::attribution::InstanceView>> {
    let resolved = agora_core::crash_engine::instance_view::resolve_crash_instance(
        ctx,
        instance_id,
        Some(&agora_game_minecraft::installed_content::MinecraftInstanceProvider),
    )?;
    Ok(Some(resolved.view))
}
