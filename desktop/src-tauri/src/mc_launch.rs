use crate::error::{LauncherError, LauncherResult};
use crate::instances;
use crate::mod_install::ensure_launch_admitted;
use crate::paths;
use crate::state::LauncherState;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::Manager;

/// Launch an instance via the official Mojang launcher delegation. Delegates
/// orchestration to core [`LaunchService`] and runs the outcome monitoring
/// in a background task.  LKG outcome recording and retention happen in core;
/// the desktop adapter only emits Tauri UI events.
fn health_policy_for_approval(
    allow_health_blockers: Option<bool>,
) -> agora_game_minecraft::launch_service::HealthPolicy {
    if allow_health_blockers.unwrap_or(false) {
        agora_game_minecraft::launch_service::HealthPolicy::WarnOnly
    } else {
        agora_game_minecraft::launch_service::HealthPolicy::BlockOnRed
    }
}

#[cfg(test)]
mod health_policy_tests {
    use super::health_policy_for_approval;
    use agora_game_minecraft::launch_service::HealthPolicy;

    #[test]
    fn only_explicit_approval_downgrades_red_health_to_warning() {
        assert_eq!(health_policy_for_approval(None), HealthPolicy::BlockOnRed);
        assert_eq!(
            health_policy_for_approval(Some(false)),
            HealthPolicy::BlockOnRed
        );
        assert_eq!(
            health_policy_for_approval(Some(true)),
            HealthPolicy::WarnOnly
        );
    }
}

#[tauri::command]
pub async fn launch_instance(
    app: tauri::AppHandle,
    state: tauri::State<'_, LauncherState>,
    instance_id: String,
    allow_health_blockers: Option<bool>,
    health_scan_token: Option<String>,
    restart_launcher: Option<bool>,
) -> LauncherResult<()> {
    let sanitized = paths::sanitize_id(&instance_id);
    if sanitized.is_empty() {
        return Err(LauncherError::Generic {
            code: "ERR_INVALID_INSTANCE".into(),
            message: "Instance ID is empty or invalid.".into(),
        });
    }
    {
        let mut shared = state.lock().await;
        // SOL-2 §19.3: a target must never start a launch while its
        // install transaction is applying. Delegated launches have no
        // launch_reservation, so an equivalent atomic start marker is
        // registered here and cleared when the delegated session ends.
        ensure_launch_admitted(&shared, &sanitized)?;
        shared.active_launches.insert(sanitized.clone());
    }

    let ctx = crate::core_context(&app)?;
    let instance_dir =
        paths::instance_dir(&app, &sanitized).map_err(|e| LauncherError::Generic {
            code: "ERR_INSTANCE_PATH".into(),
            message: e.to_string(),
        })?;

    let progress = DelegatedLaunchProgress {
        app: app.clone(),
        instance_id: sanitized.clone(),
        restart_launcher: restart_launcher.unwrap_or(false),
    };
    let request = agora_game_minecraft::launch_service::LaunchRequest {
        instance_id: sanitized.clone(),
        mode: agora_game_minecraft::launch_service::LaunchMode::Delegated,
        health_policy: health_policy_for_approval(allow_health_blockers),
        health_scan_token,
        quick_play: None,
    };
    {
        let catch_ctx = ctx.clone();
        let catch_instance = sanitized.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::games::crash_answers::catch_up(&catch_ctx, &catch_instance);
        })
        .await;
    }
    let state_for_monitor = state.inner().clone();
    let launch_result = agora_game_minecraft::launch_service::LaunchService::new(ctx.clone())
        .launch(request, &progress)
        .await;
    if launch_result.is_err() {
        // Normal failure cleanup: release the delegated start marker.
        let mut shared = state.lock().await;
        shared.active_launches.remove(&sanitized);
    }
    let result = launch_result?;

    let launched_at = std::time::SystemTime::now();
    let app_for_monitor = app.clone();
    let id_for_monitor = sanitized.clone();
    let dir_for_monitor = instance_dir;
    let snap_id = result.snapshot_id.clone();
    let session_id = result.session_id;
    // Early release: we cannot reliably know when the Mojang-launched game exits,
    // so free the install/launch block and return the UI to normal shortly after
    // handoff. The official launcher owns duplicate-launch prevention from here.
    let state_for_early = state.inner().clone();
    let app_for_early = app.clone();
    let id_for_early = sanitized.clone();
    let snap_for_early = result.snapshot_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        state_for_early
            .lock()
            .await
            .active_launches
            .remove(&id_for_early);
        use tauri::Emitter;
        let _ = app_for_early.emit(
            "game-exited",
            serde_json::json!({
                "instance_id": id_for_early,
                "outcome": "unknown",
                "snapshot_id": snap_for_early,
                "delegated": true,
            }),
        );
    });
    tokio::spawn(async move {
        // Open the session ledger before handing off, so a crash the official launcher leaves
        // behind can be diagnosed against what this launch ran with.
        let ledger = agora_core::session_ledger::open_minecraft(&ctx, &id_for_monitor);
        let ledger_started = std::time::Instant::now();
        // Core-owned wait_delegated handles monitoring, LKG recording,
        // and retention. Desktop only emits the Tauri event.
        let outcome = agora_game_minecraft::launch_service::LaunchService::wait_delegated(
            &ctx,
            &id_for_monitor,
            &dir_for_monitor,
            &snap_id,
            session_id,
            launched_at,
        )
        .await;
        // The delegated game has ended; only a clean end counts as a survival.
        if let Some(session) = ledger {
            let duration_ms =
                i64::try_from(ledger_started.elapsed().as_millis()).unwrap_or(i64::MAX);
            let _ = agora_core::session_ledger::finish_minecraft(
                &ctx,
                &session.session_id,
                0,
                &outcome,
                duration_ms,
            );
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let host: std::sync::Arc<dyn agora_plugin_api::host::ScriptHost> =
                    std::sync::Arc::new(agora_plugin_host::QuickJsHost::new());
                let _ = agora_game_minecraft::crash::diagnose_minecraft_session(
                    &ctx,
                    &session.session_id,
                    host,
                );
            });
        }
        // The delegated session ended: release the launch marker so an install
        // for this instance is permitted again (SOL-2 §19.3).
        state_for_monitor
            .lock()
            .await
            .active_launches
            .remove(&id_for_monitor);

        use tauri::Emitter;
        let _ = app_for_monitor.emit(
            "game-exited",
            serde_json::json!({
                "instance_id": id_for_monitor,
                "outcome": outcome,
                "snapshot_id": snap_id,
                "delegated": true,
            }),
        );
    });

    Ok(())
}

struct DelegatedLaunchProgress {
    app: tauri::AppHandle,
    instance_id: String,
    /// The user confirmed that Agora may close an already-running official
    /// launcher so the handoff can select this pack.
    restart_launcher: bool,
}

impl agora_game_minecraft::launch_service::LaunchProgress for DelegatedLaunchProgress {
    fn phase(&self, phase: &str, message: &str) {
        use tauri::Emitter;
        let _ = self.app.emit(
            "launch-progress",
            serde_json::json!({
                "instance_id": self.instance_id,
                "phase": phase,
                "message": message,
            }),
        );
    }

    fn phase_completed(&self, phase: &str, duration_ms: u128) {
        use tauri::Emitter;
        let _ = self.app.emit(
            "launch-progress",
            serde_json::json!({
                "instance_id": self.instance_id,
                "phase": format!("{phase}-complete"),
                "message": format!("Completed in {duration_ms} ms"),
                "duration_ms": duration_ms,
            }),
        );
    }

    fn offline(&self, note: &str) {
        use tauri::Emitter;
        let _ = self.app.emit(
            "launch-progress",
            serde_json::json!({
                "instance_id": self.instance_id,
                "phase": "offline",
                "message": note,
            }),
        );
    }

    fn started(&self, started: &agora_game_minecraft::launch_service::LaunchStarted) {
        use tauri::Emitter;
        let app = self.app.clone();
        let instance_id = self.instance_id.clone();
        let started = started.clone();
        tokio::spawn(async move {
            apply_window_on_game_start(&app, true);
            let _ = app.emit(
                "game-started",
                serde_json::json!({
                    "instance_id": instance_id,
                    "session_id": started.session_id,
                    "delegated": true,
                }),
            );
        });
    }

    fn finished(&self, _result: &agora_game_minecraft::launch_service::LaunchResult) {
        // Empty for delegated — the background monitoring task emits
        // `game-exited` when the monitored log shows game exit.
    }

    fn handoff(
        &self,
        _identity: &agora_game_minecraft::launch_planner::LaunchIdentity,
    ) -> LauncherResult<()> {
        instances::launch_instance(&self.app, &self.instance_id, self.restart_launcher)
    }
}

/// Launch an instance with an optional recovery action performed before the
/// launch. The recovery action (provision Java or repair loader) runs in the
/// same backend operation; if it fails the launch is aborted. Uses the same
/// process/session machinery as [`launch_instance_direct`].
///
/// - `action.None` → plain direct launch (same as `launch_instance_direct`)
/// - `action.ProvisionJava { major }` → provision runtime then retry
/// - `action.RepairLoader` → force-reinstall loader then retry
///
/// Always uses Direct mode (recovery actions only make sense for direct
/// launches). Returns the PID on success.
#[tauri::command]
pub async fn launch_instance_with_recovery(
    app: tauri::AppHandle,
    state: tauri::State<'_, LauncherState>,
    instance_id: String,
    action: agora_game_minecraft::launch_service::LaunchRecoveryAction,
    allow_health_blockers: Option<bool>,
    health_scan_token: Option<String>,
) -> LauncherResult<u32> {
    use tokio::sync::oneshot;

    let sanitized = paths::sanitize_id(&instance_id);
    if sanitized.is_empty() {
        return Err(LauncherError::Generic {
            code: "ERR_INVALID_INSTANCE".into(),
            message: "Instance ID is empty or invalid.".into(),
        });
    }
    {
        let shared = state.lock().await;
        // Multiple instances may run at once, and the same instance may be
        // launched more than once. What must not overlap is two launches of the
        // *same* instance while its directory is still being materialized.
        if shared.launch_reservations.contains(&sanitized) {
            return Err(LauncherError::Generic {
                code: "ERR_ALREADY_RUNNING".into(),
                message: "This instance is already starting.".into(),
            });
        }
    }

    let ctx = crate::core_context(&app)?;
    if !agora_game_minecraft::instance_service::InstanceService::new(ctx.clone())
        .resolve_direct_launch(&sanitized, true)?
    {
        return Err(LauncherError::Generic {
            code: "ERR_INSTANCE_DELEGATED_ONLY".into(),
            message: "This imported instance requires delegated launch through the official Minecraft Launcher.".into(),
        });
    }
    let (started_tx, started_rx) = oneshot::channel::<LauncherResult<u32>>();
    {
        let mut shared = state.lock().await;
        // SOL-2 §19.3: the reservation is the atomic final transition. Re-check
        // running/reservation AND reject an active install under the same lock
        // (closes the preflight -> reservation race).
        // Multiple instances may run at once, and the same instance may be
        // launched more than once. What must not overlap is two launches of the
        // *same* instance while its directory is still being materialized.
        if shared.launch_reservations.contains(&sanitized) {
            return Err(LauncherError::Generic {
                code: "ERR_ALREADY_RUNNING".into(),
                message: "This instance is already starting.".into(),
            });
        }
        ensure_launch_admitted(&shared, &sanitized)?;
        shared.launch_reservations.insert(sanitized.clone());
    }
    let progress = TauriLaunchProgress::new(
        app.clone(),
        state.inner().clone(),
        sanitized.clone(),
        started_tx,
    );
    let reservation_id = sanitized.clone();
    let request = agora_game_minecraft::launch_service::LaunchRequest {
        instance_id: sanitized,
        mode: agora_game_minecraft::launch_service::LaunchMode::Direct,
        health_policy: health_policy_for_approval(allow_health_blockers),
        health_scan_token,
        quick_play: None,
    };
    {
        let catch_ctx = ctx.clone();
        let catch_instance = request.instance_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::games::crash_answers::catch_up(&catch_ctx, &catch_instance);
        })
        .await;
    }
    let task = tokio::spawn(async move {
        agora_game_minecraft::launch_service::LaunchService::new(ctx)
            .launch_with_recovery(request, action, &progress)
            .await
    });

    let result = match started_rx.await {
        Ok(Ok(pid)) => Ok(pid),
        Ok(Err(error)) => Err(error),
        Err(_) => match task.await {
            Ok(Ok(_)) => Err(LauncherError::Generic {
                code: "ERR_LAUNCH_START_SIGNAL".into(),
                message: "Launch completed without a start signal.".into(),
            }),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(LauncherError::Generic {
                code: "ERR_LAUNCH_TASK".into(),
                message: error.to_string(),
            }),
        },
    };
    if result.is_err() {
        let mut shared = state.lock().await;
        shared.launch_reservations.remove(&reservation_id);
    }
    result
}

/// Direct Java spawn — Agora owns the launch process instead of delegating to Mojang launcher.
/// Core assigns the session ID; desktop mirrors it for presentation only.
#[tauri::command]
pub async fn launch_instance_direct(
    app: tauri::AppHandle,
    state: tauri::State<'_, LauncherState>,
    instance_id: String,
    allow_health_blockers: Option<bool>,
    health_scan_token: Option<String>,
    quick_play: Option<agora_game_minecraft::launch_planner::QuickPlay>,
) -> LauncherResult<u32> {
    use tokio::sync::oneshot;

    let sanitized = paths::sanitize_id(&instance_id);
    if sanitized.is_empty() {
        return Err(LauncherError::Generic {
            code: "ERR_INVALID_INSTANCE".into(),
            message: "Instance ID is empty or invalid.".into(),
        });
    }
    {
        let shared = state.lock().await;
        // Multiple instances may run at once, and the same instance may be
        // launched more than once. What must not overlap is two launches of the
        // *same* instance while its directory is still being materialized.
        if shared.launch_reservations.contains(&sanitized) {
            return Err(LauncherError::Generic {
                code: "ERR_ALREADY_RUNNING".into(),
                message: "This instance is already starting.".into(),
            });
        }
    }

    let ctx = crate::core_context(&app)?;
    if !agora_game_minecraft::instance_service::InstanceService::new(ctx.clone())
        .resolve_direct_launch(&sanitized, true)?
    {
        return Err(LauncherError::Generic {
            code: "ERR_INSTANCE_DELEGATED_ONLY".into(),
            message: "This imported instance requires delegated launch through the official Minecraft Launcher.".into(),
        });
    }
    let (started_tx, started_rx) = oneshot::channel::<LauncherResult<u32>>();
    {
        let mut shared = state.lock().await;
        // SOL-2 §19.3: the reservation is the atomic final transition. Re-check
        // running/reservation AND reject an active install under the same lock
        // (closes the preflight -> reservation race).
        // Multiple instances may run at once, and the same instance may be
        // launched more than once. What must not overlap is two launches of the
        // *same* instance while its directory is still being materialized.
        if shared.launch_reservations.contains(&sanitized) {
            return Err(LauncherError::Generic {
                code: "ERR_ALREADY_RUNNING".into(),
                message: "This instance is already starting.".into(),
            });
        }
        ensure_launch_admitted(&shared, &sanitized)?;
        shared.launch_reservations.insert(sanitized.clone());
    }
    // `sanitized` is moved into the progress reporter; keep a copy so the
    // failure path can release this instance's reservation.
    let reservation_id = sanitized.clone();
    let progress =
        TauriLaunchProgress::new(app.clone(), state.inner().clone(), sanitized, started_tx);
    let request = agora_game_minecraft::launch_service::LaunchRequest {
        instance_id: progress.instance_id.clone(),
        mode: agora_game_minecraft::launch_service::LaunchMode::Direct,
        health_policy: health_policy_for_approval(allow_health_blockers),
        health_scan_token,
        quick_play,
    };
    {
        let catch_ctx = ctx.clone();
        let catch_instance = request.instance_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::games::crash_answers::catch_up(&catch_ctx, &catch_instance);
        })
        .await;
    }
    let task = tokio::spawn(async move {
        agora_game_minecraft::launch_service::LaunchService::new(ctx)
            .launch(request, &progress)
            .await
    });

    let result = match started_rx.await {
        Ok(Ok(pid)) => Ok(pid),
        Ok(Err(error)) => Err(error),
        Err(_) => match task.await {
            Ok(Ok(_)) => Err(LauncherError::Generic {
                code: "ERR_LAUNCH_START_SIGNAL".into(),
                message: "Launch completed without a start signal.".into(),
            }),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(LauncherError::Generic {
                code: "ERR_LAUNCH_TASK".into(),
                message: error.to_string(),
            }),
        },
    };
    if result.is_err() {
        let mut shared = state.lock().await;
        shared.launch_reservations.remove(&reservation_id);
    }
    result
}

struct TauriLaunchProgress {
    app: tauri::AppHandle,
    state: LauncherState,
    instance_id: String,
    started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<LauncherResult<u32>>>>,
    session_id: std::sync::Mutex<Option<u64>>,
    /// Open `launch_history` row, the clock it started on, and the session ledger id, so
    /// `finished` can close both out. Local-only; see `agora_core::launch_history`.
    history: std::sync::Mutex<Option<(i64, std::time::Instant, String)>>,
    log_sender: std::sync::mpsc::SyncSender<QueuedGameLogLine>,
    dropped_log_lines: Arc<AtomicU64>,
}

#[derive(Debug)]
struct QueuedGameLogLine {
    line: String,
    stream: String,
    session_id: Option<u64>,
}

const GAME_LOG_QUEUE_CAPACITY: usize = 4096;
const GAME_LOG_BATCH_CAPACITY: usize = 256;
const GAME_LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

impl TauriLaunchProgress {
    fn new(
        app: tauri::AppHandle,
        state: LauncherState,
        instance_id: String,
        started: tokio::sync::oneshot::Sender<LauncherResult<u32>>,
    ) -> Self {
        let (log_sender, log_receiver) = std::sync::mpsc::sync_channel(GAME_LOG_QUEUE_CAPACITY);
        let dropped_log_lines = Arc::new(AtomicU64::new(0));
        spawn_game_log_bridge(
            app.clone(),
            instance_id.clone(),
            log_receiver,
            dropped_log_lines.clone(),
        );
        Self {
            app,
            state,
            instance_id,
            started: Mutex::new(Some(started)),
            session_id: Mutex::new(None),
            history: Mutex::new(None),
            log_sender,
            dropped_log_lines,
        }
    }
}

fn spawn_game_log_bridge(
    app: tauri::AppHandle,
    instance_id: String,
    receiver: std::sync::mpsc::Receiver<QueuedGameLogLine>,
    dropped_log_lines: Arc<AtomicU64>,
) {
    let _ = std::thread::Builder::new()
        .name("agora-game-log-bridge".into())
        .spawn(move || {
            let mut batch = Vec::with_capacity(GAME_LOG_BATCH_CAPACITY);
            let mut next_flush = Instant::now() + GAME_LOG_FLUSH_INTERVAL;
            loop {
                let wait = next_flush.saturating_duration_since(Instant::now());
                match receiver.recv_timeout(wait) {
                    Ok(message) => batch.push(message),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        emit_game_log_batch(
                            &app,
                            &instance_id,
                            &mut batch,
                            dropped_log_lines.as_ref(),
                        );
                        break;
                    }
                }

                if batch.len() >= GAME_LOG_BATCH_CAPACITY || Instant::now() >= next_flush {
                    emit_game_log_batch(&app, &instance_id, &mut batch, dropped_log_lines.as_ref());
                    next_flush = Instant::now() + GAME_LOG_FLUSH_INTERVAL;
                }
            }
        });
}

fn queue_game_log(
    sender: &std::sync::mpsc::SyncSender<QueuedGameLogLine>,
    dropped_log_lines: &AtomicU64,
    message: QueuedGameLogLine,
) {
    if sender.try_send(message).is_err() {
        dropped_log_lines.fetch_add(1, Ordering::Relaxed);
    }
}

fn emit_game_log_batch(
    app: &tauri::AppHandle,
    instance_id: &str,
    batch: &mut Vec<QueuedGameLogLine>,
    dropped_log_lines: &AtomicU64,
) {
    use tauri::Emitter;

    let dropped_lines = dropped_log_lines.swap(0, Ordering::Relaxed);
    if batch.is_empty() && dropped_lines == 0 {
        return;
    }
    let session_id = batch.last().and_then(|entry| entry.session_id);
    let lines = batch
        .drain(..)
        .map(|entry| {
            serde_json::json!({
                "line": entry.line,
                "stream": entry.stream,
            })
        })
        .collect::<Vec<_>>();
    let _ = app.emit(
        "game-log-batch",
        serde_json::json!({
            "lines": lines,
            "dropped_lines": dropped_lines,
            "instance_id": instance_id,
            "session_id": session_id,
        }),
    );
}

impl agora_game_minecraft::launch_service::LaunchProgress for TauriLaunchProgress {
    fn phase(&self, phase: &str, message: &str) {
        use tauri::Emitter;
        let _ = self.app.emit(
            "launch-progress",
            serde_json::json!({
                "instance_id": self.instance_id,
                "phase": phase,
                "message": message,
            }),
        );
    }

    fn phase_completed(&self, phase: &str, duration_ms: u128) {
        use tauri::Emitter;
        let _ = self.app.emit(
            "launch-progress",
            serde_json::json!({
                "instance_id": self.instance_id,
                "phase": format!("{phase}-complete"),
                "message": format!("Completed in {duration_ms} ms"),
                "duration_ms": duration_ms,
            }),
        );
    }

    fn offline(&self, note: &str) {
        use tauri::Emitter;
        let _ = self.app.emit(
            "launch-progress",
            serde_json::json!({
                "instance_id": self.instance_id,
                "phase": "offline",
                "message": note,
            }),
        );
    }

    fn java_progress(&self, message: &str, percent: Option<f64>) {
        use tauri::Emitter;
        let _ = self.app.emit(
            "launch-progress",
            serde_json::json!({
                "instance_id": self.instance_id,
                "phase": "provisioning-java",
                "message": message,
                "percent": percent,
            }),
        );
    }

    fn files(&self, progress: &agora_game_minecraft::launch_stage::FileProgress) {
        use tauri::Emitter;
        let _ = self.app.emit(
            "launch-progress",
            serde_json::json!({
                "instance_id": self.instance_id,
                "phase": "materializing",
                "message": format!("Verifying {}", progress.kind.as_str()),
                "files": {
                    "kind": progress.kind.as_str(),
                    "done": progress.done,
                    "total": progress.total,
                },
            }),
        );
    }

    fn started(&self, started: &agora_game_minecraft::launch_service::LaunchStarted) {
        use tauri::Emitter;
        let sender = self.started.lock().ok().and_then(|mut value| value.take());
        if let Ok(mut session_id) = self.session_id.lock() {
            *session_id = Some(started.session_id);
        }
        // Open a local history row and the session ledger. Best-effort throughout: losing a
        // history row must never interfere with actually launching the game.
        if let Ok(ctx) = crate::core_context(&self.app) {
            let opened = agora_core::session_ledger::open_minecraft(&ctx, &self.instance_id);
            if let (Some(session), Ok(mut slot)) = (opened, self.history.lock()) {
                *slot = Some((
                    session.row_id,
                    std::time::Instant::now(),
                    session.session_id,
                ));
            }
        }

        let app = self.app.clone();
        let state = self.state.clone();
        let instance_id = self.instance_id.clone();
        let started = started.clone();
        tokio::spawn(async move {
            let mut shared = state.lock().await;
            // Reservation matched by instance_id — core assigns session_id.
            if shared.launch_reservations.remove(instance_id.as_str()) {
                shared.running_processes.insert(
                    started.session_id,
                    agora_game_minecraft::state::RunningProcess {
                        instance_id: instance_id.clone(),
                        pid: started.pid,
                        session_id: started.session_id,
                    },
                );
            }
            apply_window_on_game_start(&app, false);
            let _ = app.emit(
                "game-started",
                serde_json::json!({
                    "instance_id": instance_id,
                    "pid": started.pid,
                    "session_id": started.session_id,
                }),
            );
            if let Some(sender) = sender {
                let _ = sender.send(Ok(started.pid));
            }
        });
    }

    fn log(&self, stream: &str, line: &str) {
        let session_id = self.session_id.lock().ok().and_then(|value| *value);
        let message = QueuedGameLogLine {
            line: line.to_owned(),
            stream: stream.to_owned(),
            session_id,
        };
        queue_game_log(&self.log_sender, self.dropped_log_lines.as_ref(), message);
    }

    fn finished(&self, result: &agora_game_minecraft::launch_service::LaunchResult) {
        use tauri::Emitter;

        // The direct game process has ended; only a clean end counts as a survival.

        // Close out the local history row, then trim. Best-effort: a lost row
        // is a lost row, not a failed launch.
        let opened = self.history.lock().ok().and_then(|mut slot| slot.take());
        if let (Some((id, since, ledger_session)), Ok(ctx)) =
            (opened, crate::core_context(&self.app))
        {
            let duration_ms = i64::try_from(since.elapsed().as_millis()).unwrap_or(i64::MAX);
            if let Ok(conn) = ctx.db() {
                use agora_core::lkg::LaunchOutcome;
                let outcome = match result.outcome {
                    // Abandoned is a clean exit that happened to be brief, so
                    // it belongs with Ok rather than being counted as a crash.
                    LaunchOutcome::Success | LaunchOutcome::Abandoned => {
                        agora_core::launch_history::LaunchResult::Ok
                    }
                    LaunchOutcome::Crash => agora_core::launch_history::LaunchResult::Crashed,
                    LaunchOutcome::Cancelled => agora_core::launch_history::LaunchResult::Stopped,
                    LaunchOutcome::Unknown => agora_core::launch_history::LaunchResult::Unknown,
                };
                let _ = agora_core::launch_history::finish_launch(
                    &conn,
                    id,
                    None,
                    Some(duration_ms),
                    outcome,
                    None,
                );
                let _ = agora_core::launch_history::prune_history(&conn, &self.instance_id);
            }
            // Close the ledger from the launch service's own outcome, then diagnose the session as
            // soon as it ends, before a logger can rotate its evidence away.
            let _ = agora_core::session_ledger::finish_minecraft(
                &ctx,
                &ledger_session,
                result.pid,
                &result.outcome,
                duration_ms,
            );
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let host: std::sync::Arc<dyn agora_plugin_api::host::ScriptHost> =
                    std::sync::Arc::new(agora_plugin_host::QuickJsHost::new());
                let _ = agora_game_minecraft::crash::diagnose_minecraft_session(
                    &ctx,
                    &ledger_session,
                    host,
                );
            });
        }

        let app = self.app.clone();
        let state = self.state.clone();
        let instance_id = self.instance_id.clone();
        let result = result.clone();
        tokio::spawn(async move {
            let mut shared = state.lock().await;
            shared.running_processes.remove(&result.session_id);
            if shared.running_processes.is_empty() {
                restore_window_after_game(&app);
            }
            let _ = app.emit(
                "game-exited",
                serde_json::json!({
                    "instance_id": instance_id,
                    "pid": result.pid,
                    "session_id": result.session_id,
                    "outcome": result.outcome,
                    "snapshot_id": result.snapshot_id,
                }),
            );
        });
    }
}

/// Returns every currently tracked direct-launch process.
///
/// Several instances may run at once, and the same instance may be launched
/// more than once, so this is a list. The core session manager is
/// authoritative: any session it no longer holds has exited or been
/// terminated, and is pruned from the presentation map here.
#[tauri::command]
pub async fn query_launch_state(
    app: tauri::AppHandle,
    state: tauri::State<'_, LauncherState>,
) -> LauncherResult<Vec<agora_game_minecraft::state::RunningProcess>> {
    let ctx = crate::core_context(&app)?;

    // Phase 1 — snapshot the presentation map under the AppState lock.
    let tracked: Vec<agora_game_minecraft::state::RunningProcess> = {
        let s = state.lock().await;
        s.running_processes.values().cloned().collect()
    };

    // Phase 2 — consult the authoritative manager for each session.
    let mut live = Vec::new();
    let mut stale = Vec::new();
    for running in tracked {
        if ctx
            .process_session_manager
            .get(running.session_id)
            .is_some()
        {
            live.push(running);
        } else {
            stale.push(running.session_id);
        }
    }

    if !stale.is_empty() {
        let mut s = state.lock().await;
        for session_id in stale {
            s.running_processes.remove(&session_id);
        }
    }

    // Stable order so the frontend does not reshuffle rows between polls.
    live.sort_by_key(|running| running.session_id);
    Ok(live)
}

/// Kill the backend-owned direct-launch process, if any.
///
/// Delegates verification and signalling to the core-owned
/// [`ProcessSessionManager`] and falls back to AppState for frontend
/// presentation fields.
#[tauri::command]
pub async fn kill_process(
    app: tauri::AppHandle,
    state: tauri::State<'_, LauncherState>,
    pid: u32,
) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;

    // Phase 1 — snapshot session_id from AppState.
    let session_id = {
        let s = state.lock().await;
        // A PID is unique among live processes, so this identifies at most one
        // session. The authoritative OS-identity check still happens in
        // ProcessSessionManager::terminate below — this only decides which
        // session to ask about.
        let Some(running) = s.running_processes.values().find(|rp| rp.pid == pid) else {
            return Err(LauncherError::Generic {
                code: "ERR_NOT_OWNED".into(),
                message: format!("PID {pid} is not owned by Agora (no such tracked process)"),
            });
        };
        running.session_id
    };

    // Phase 2 — delegate verify + kill to the authoritative manager.
    match ctx.process_session_manager.terminate(session_id, pid) {
        Ok(()) => {
            // Phase 3 — clean up AppState presentation fields.
            let mut s = state.lock().await;
            s.running_processes.remove(&session_id);
            s.user_cancelled_launches.insert(session_id);
            Ok(())
        }
        Err(agora_core::error::LauncherError::ProcessStale { pid: stale_pid, .. }) => {
            // Stale — clear AppState fields so frontend does not show a
            // zombie process.
            let mut s = state.lock().await;
            s.running_processes.remove(&session_id);
            Err(agora_core::error::LauncherError::ProcessStale {
                pid: stale_pid,
                detail: "Stale process detected during kill".into(),
            })
        }
        Err(other) => Err(other),
    }
}

/// Set when Agora minimized or hid its window for a game, so only a window
/// Agora moved is put back.
static WINDOW_STASHED_FOR_GAME: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Minimize or hide the launcher when a game starts, per the
/// `launcher_on_game_start` setting (`keep`, `minimize`, `hide`). A delegated
/// launch never reports its exit back, so it is only ever minimized: a hidden
/// window would have nothing to bring it back.
fn apply_window_on_game_start(app: &tauri::AppHandle, delegated: bool) {
    let mode = crate::core_context(app)
        .ok()
        .and_then(|ctx| ctx.db().ok())
        .and_then(|conn| {
            agora_core::db::get_setting(&conn, "launcher_on_game_start")
                .ok()
                .flatten()
        })
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let moved = match mode.as_str() {
        "hide" if !delegated => window.hide().is_ok(),
        "hide" | "minimize" => window.minimize().is_ok(),
        _ => false,
    };
    if moved && !delegated {
        WINDOW_STASHED_FOR_GAME.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Bring the launcher back after the last directly launched game exits, if
/// Agora put it away.
fn restore_window_after_game(app: &tauri::AppHandle) {
    if WINDOW_STASHED_FOR_GAME.swap(false, std::sync::atomic::Ordering::SeqCst) {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
    }
}

// ---------------------------------------------------------------------------
// Local launch history
// ---------------------------------------------------------------------------

/// Recorded launches for an instance, newest first, plus a summary.
///
/// Local only — this data has no endpoint and is deleted with the instance.
#[derive(serde::Serialize)]
pub struct LaunchHistoryView {
    pub records: Vec<agora_core::launch_history::LaunchRecord>,
    pub stats: agora_core::launch_history::LaunchStats,
}

#[tauri::command]
pub async fn get_launch_history(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<LaunchHistoryView> {
    let sanitized = paths::sanitize_id(&instance_id);
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        let conn = ctx.db().map_err(|e| LauncherError::Generic {
            code: "ERR_LOCAL_STATE_FAILED".into(),
            message: e.to_string(),
        })?;
        let records = agora_core::launch_history::list_history(
            &conn,
            &sanitized,
            agora_core::launch_history::HISTORY_LIMIT,
        )
        .map_err(|e| LauncherError::Generic {
            code: "ERR_LOCAL_STATE_FAILED".into(),
            message: e.to_string(),
        })?;
        let stats = agora_core::launch_history::summarize(&records);
        Ok(LaunchHistoryView { records, stats })
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

#[cfg(test)]
mod tests {
    use super::{queue_game_log, QueuedGameLogLine};

    #[test]
    fn game_log_queue_drops_overflow_without_blocking() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let dropped = std::sync::atomic::AtomicU64::new(0);
        queue_game_log(
            &sender,
            &dropped,
            QueuedGameLogLine {
                line: "first".into(),
                stream: "stdout".into(),
                session_id: Some(1),
            },
        );
        queue_game_log(
            &sender,
            &dropped,
            QueuedGameLogLine {
                line: "overflow".into(),
                stream: "stderr".into(),
                session_id: Some(1),
            },
        );

        assert_eq!(
            dropped.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "a full UI queue must drop rather than block the JVM pipe reader"
        );
        assert_eq!(receiver.try_recv().unwrap().line, "first");
    }
}
