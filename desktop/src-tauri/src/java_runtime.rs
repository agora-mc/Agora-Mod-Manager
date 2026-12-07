use crate::error::{LauncherError, LauncherResult};
use crate::state::LauncherState;
use std::sync::LazyLock;

/// Compute the JVM preview using the same GC and pre-touch rules as launch.
#[tauri::command]
pub fn compute_gc_args(
    _state: tauri::State<'_, LauncherState>,
    java_version: u32,
    requested_heap_mb: i64,
    manual_args: String,
    gc_mode: String,
    always_pre_touch: bool,
) -> agora_game_minecraft::gc::GcResult {
    let override_profile = match gc_mode.trim().to_ascii_lowercase().as_str() {
        "high_efficiency" => Some(agora_game_minecraft::gc::GcProfile::HighEfficiency),
        "low_latency" => Some(agora_game_minecraft::gc::GcProfile::LowLatency),
        "manual" => Some(agora_game_minecraft::gc::GcProfile::Manual),
        _ => None,
    };
    agora_game_minecraft::gc::compute_gc_with_pre_touch(
        java_version,
        requested_heap_mb,
        &manual_args,
        override_profile,
        Some(always_pre_touch),
    )
}

// ---------------------------------------------------------------------------
// Shared-runtime disk reclaim
// ---------------------------------------------------------------------------

/// Dry-run scan of the shared `minecraft-runtime/` tree. Never deletes.
#[tauri::command]
pub async fn scan_runtime_prune(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
) -> LauncherResult<agora_game_minecraft::prune_service::PruneReport> {
    let ctx = crate::core_context(&app)?;
    let scan_ctx = ctx.clone();
    ctx.task_scheduler
        .run_blocking(
            agora_core::task_scheduler::BlockingPriority::UserInitiated,
            move || agora_game_minecraft::prune_service::scan_locked(&scan_ctx),
        )
        .await
        .map_err(|e| LauncherError::Generic {
            code: "ERR_PRUNE_TASK".into(),
            message: format!("Reclaim scan task failed: {e}"),
        })?
}

/// Delete the chosen categories. Only ever reached from an explicit user
/// confirmation of a scan the user has already seen.
#[tauri::command]
pub async fn run_runtime_prune(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    categories: Vec<agora_game_minecraft::prune_service::PruneCategory>,
) -> LauncherResult<agora_game_minecraft::prune_service::PruneResult> {
    if categories.is_empty() {
        return Err(LauncherError::Generic {
            code: "ERR_PRUNE_EMPTY".into(),
            message: "Choose at least one category to reclaim.".into(),
        });
    }
    let ctx = crate::core_context(&app)?;
    let prune_ctx = ctx.clone();
    ctx.task_scheduler
        .run_blocking(
            agora_core::task_scheduler::BlockingPriority::UserInitiated,
            move || agora_game_minecraft::prune_service::prune_locked(&prune_ctx, &categories),
        )
        .await
        .map_err(|e| LauncherError::Generic {
            code: "ERR_PRUNE_TASK".into(),
            message: format!("Reclaim task failed: {e}"),
        })?
}

// ---------------------------------------------------------------------------
// Java runtime management commands (Stage 3)
// ---------------------------------------------------------------------------

/// Process-wide per-major mutex to prevent duplicate runtime downloads for
/// the same Java major version.
static JAVA_RUNTIME_MUTEXES: LazyLock<
    std::sync::Mutex<std::collections::HashMap<u32, std::sync::Arc<tokio::sync::Mutex<()>>>>,
> = LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Get or create a per-major download mutex.
fn java_runtime_mutex(major: u32) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    // A panic elsewhere must not turn this registry into a second panic.
    let mut map = JAVA_RUNTIME_MUTEXES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.entry(major)
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Process-wide map of operation ID → cancellation flag for Java runtime provisioning.
/// Operations register an `Arc<AtomicBool>` before starting and remove it on completion.
static JAVA_RUNTIME_CANCELLATIONS: LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>,
    >,
> = LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Register a cancellation flag for a java runtime operation.
/// Returns the key and the shared flag.
fn register_java_runtime_cancel(
    operation_id: &str,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut map = JAVA_RUNTIME_CANCELLATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.insert(operation_id.to_string(), flag.clone());
    (operation_id.to_string(), flag)
}

/// RAII guard that unregisters a Java runtime cancellation flag on drop.
/// Ensures cleanup on all return paths, panics, and join errors.
struct CancelGuard {
    operation_id: String,
}

impl CancelGuard {
    fn new(operation_id: &str) -> Self {
        // register_java_runtime_cancel is called separately to get the flag;
        // this guard only handles unregistration on drop.
        Self {
            operation_id: operation_id.to_string(),
        }
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        // A panic while the map was held poisons it. Unwrapping here would
        // panic inside `Drop` — an abort if this drop already runs during an
        // unwind — and leak the entry for good.
        let mut map = JAVA_RUNTIME_CANCELLATIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(&self.operation_id);
    }
}

/// Cancel a Java runtime provisioning operation by operation ID.
#[tauri::command]
pub async fn cancel_java_runtime(operation_id: String) -> LauncherResult<()> {
    let map = JAVA_RUNTIME_CANCELLATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(flag) = map.get(&operation_id) {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    } else {
        Err(LauncherError::Generic {
            code: "ERR_CANCEL_NOT_FOUND".into(),
            message: format!("No active java runtime operation with id '{operation_id}'"),
        })
    }
}

/// Summary of a detected or managed Java runtime.
#[derive(Debug, Clone, serde::Serialize)]
pub struct JavaRuntimeSummary {
    pub path: String,
    pub version: u32,
    pub version_string: String,
    pub source: String,
    pub arch: Option<String>,
}

impl From<agora_game_minecraft::java::JavaInstallation> for JavaRuntimeSummary {
    fn from(j: agora_game_minecraft::java::JavaInstallation) -> Self {
        Self {
            path: j.path.to_string_lossy().to_string(),
            version: j.version,
            version_string: j.version_string,
            source: format!("{:?}", j.source),
            arch: j.arch,
        }
    }
}

/// List all discovered Java runtimes (managed + Mojang + system).
///
/// Discovery goes through the core `RuntimeService`, which is cache-first:
/// a valid persisted inventory is reused, so a warm call spawns NO
/// `java -XshowSettings:properties -version` probes. Calling
/// `java::detect_java_candidates` directly from here re-probed every JRE on
/// the machine on every call — one subprocess per Mojang-bundled and system
/// runtime — which is why this read dominated the High Interaction load.
#[tauri::command]
pub async fn list_java_runtimes(app: tauri::AppHandle) -> LauncherResult<Vec<JavaRuntimeSummary>> {
    let ctx = crate::core_context(&app)?;

    // Read global java_path setting to prepend as Override source.
    let global_java = agora_core::settings::SettingsService::new(ctx.clone())
        .get_string("java_path")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());

    let summaries = tokio::task::spawn_blocking(move || {
        let candidates = agora_game_minecraft::runtime_service::RuntimeService::new(ctx)
            .list_candidates()
            .unwrap_or_default();
        let mut results: Vec<JavaRuntimeSummary> = candidates
            .into_iter()
            .map(JavaRuntimeSummary::from)
            .collect();

        // Prepend global java_path if valid and not a duplicate.
        if let Some(ref java_path) = global_java {
            let java_path = java_path.trim().to_string();
            if !java_path.is_empty()
                && !results.iter().any(|r| r.path == java_path)
                && std::path::Path::new(&java_path).is_file()
            {
                if let Some(inst) =
                    agora_game_minecraft::java::inspect_java(std::path::Path::new(&java_path))
                {
                    results.insert(
                        0,
                        JavaRuntimeSummary {
                            path: inst.path.to_string_lossy().to_string(),
                            version: inst.version,
                            version_string: inst.version_string,
                            source: "Override".to_string(),
                            arch: inst.arch,
                        },
                    );
                }
            }
        }

        results
    })
    .await
    .map_err(|e| LauncherError::Generic {
        code: "ERR_JAVA_DETECTION".into(),
        message: format!("Java detection task failed: {e}"),
    })?;

    Ok(summaries)
}

/// Ensure a managed Java runtime for the given major version is installed.
/// Uses a per-major mutex to prevent duplicate downloads.
/// Returns a summary of the provisioned runtime.
///
/// Accepts an optional `operation_id` for cancellation; if omitted a stable
/// key `"settings-{major}"` is used.
#[tauri::command]
pub async fn ensure_java_runtime(
    app: tauri::AppHandle,
    major: u32,
    operation_id: Option<String>,
) -> LauncherResult<JavaRuntimeSummary> {
    use tauri::Emitter;

    // Stable operation ID when caller doesn't provide one.
    let op_id = operation_id.unwrap_or_else(|| format!("settings-{major}"));

    let ctx = crate::core_context(&app)?;
    let runtimes_root = ctx.paths.java_runtimes_root();
    let catalog = agora_game_minecraft::context::runtime_catalog(&ctx).snapshot();
    let policy = agora_game_api::GameHost::launch_network_policy(&ctx)?;

    // Check network policy.
    agora_core::game_host::check_launch_policy(
        &policy,
        agora_game_api::NetworkCategory::JavaRuntime,
    )?;

    // Acquire per-major mutex to prevent concurrent download of the same version.
    let major_mutex = java_runtime_mutex(major);
    let _major_lock = major_mutex.lock().await;

    // Register cancellation flag and RAII guard for automatic cleanup on return/panic/error.
    let (_op_id, cancel_flag) = register_java_runtime_cancel(&op_id);
    let _cancel_guard = CancelGuard::new(&op_id);

    // Use a channel-based progress bridge so the progress impl can be 'static.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Option<f64>)>();
    let app_clone = app.clone();

    // Spawn a task to forward progress events to Tauri.
    let _progress_task = tokio::spawn(async move {
        while let Some((msg, pct)) = rx.recv().await {
            let stage = if pct.is_some_and(|p| p >= 100.0) {
                "ready"
            } else {
                "downloading"
            };
            let _ = app_clone.emit(
                "java-runtime-progress",
                serde_json::json!({
                    "instance_id": "",
                    "major": major,
                    "stage": stage,
                    "message": msg,
                    "percent": pct.unwrap_or(0.0),
                }),
            );
        }
    });

    let cancel_for_progress = cancel_flag.clone();
    let ensured = tokio::task::spawn_blocking(move || {
        struct ChannelProgress {
            sender: tokio::sync::mpsc::UnboundedSender<(String, Option<f64>)>,
            cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
        }
        impl agora_game_minecraft::runtime_manager::RuntimeProgress for ChannelProgress {
            fn on_progress(&self, message: &str, percent: Option<f64>) {
                let _ = self.sender.send((message.to_string(), percent));
            }
            fn is_cancelled(&self) -> bool {
                self.cancel.load(std::sync::atomic::Ordering::SeqCst)
            }
        }
        let progress = ChannelProgress {
            sender: tx,
            cancel: cancel_for_progress,
        };
        agora_game_minecraft::runtime_manager::ensure_runtime(
            &runtimes_root,
            major,
            &catalog,
            &policy,
            Some(&progress),
            Some(&ctx),
        )
    })
    .await
    .map_err(|_| LauncherError::Generic {
        code: "ERR_ENSURE_RUNTIME".into(),
        message: format!("Failed to provision Java {major} runtime."),
    })??;

    Ok(JavaRuntimeSummary::from(ensured))
}

/// Remove unused managed Java runtimes (keep newest per major).
/// Returns the number of runtimes that were removed.
#[tauri::command]
pub async fn remove_unused_java_runtimes(app: tauri::AppHandle) -> LauncherResult<usize> {
    let ctx = crate::core_context(&app)?;
    let runtimes_root = ctx.paths.java_runtimes_root();
    let catalog = agora_game_minecraft::context::runtime_catalog(&ctx).snapshot();

    let removed = tokio::task::spawn_blocking(move || {
        agora_game_minecraft::runtime_manager::remove_unused(&runtimes_root, &catalog, &[])
    })
    .await
    .map_err(|e| LauncherError::Generic {
        code: "ERR_REMOVE_UNUSED".into(),
        message: format!("Remove unused runtimes task failed: {e}"),
    })??;

    Ok(removed)
}

/// Inspect a Java executable at the given path and return its summary.
/// Used for picker validation before the user saves a custom Java path.
#[tauri::command]
pub async fn inspect_java_executable(path: String) -> LauncherResult<JavaRuntimeSummary> {
    let p = std::path::PathBuf::from(&path);
    if !p.is_file() {
        return Err(LauncherError::Generic {
            code: "ERR_JAVA_PATH_NOT_FILE".into(),
            message: format!("Java executable not found at: {path}"),
        });
    }
    let insp = tokio::task::spawn_blocking(move || agora_game_minecraft::java::inspect_java(&p))
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_JAVA_INSPECT".into(),
            message: format!("Failed to inspect Java at: {path}"),
        })?
        .ok_or_else(|| LauncherError::Generic {
            code: "ERR_JAVA_INSPECT_FAILED".into(),
            message: format!("Could not parse Java version info from: {path}"),
        })?;

    Ok(JavaRuntimeSummary::from(insp))
}

/// Update per-instance Java path and incompatible override setting.
/// Pass `path` as null to clear the per-instance override.
#[tauri::command]
pub async fn update_instance_java(
    app: tauri::AppHandle,
    instance_id: String,
    path: Option<String>,
    allow_incompatible: bool,
    custom_args: Option<String>,
) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;
    let service = agora_game_minecraft::instance_service::InstanceService::new(ctx);
    service.update_java(
        &instance_id,
        path.as_deref(),
        allow_incompatible,
        custom_args.as_deref(),
    )
}

/// Update the structured JVM tuning controls for an instance.
#[tauri::command]
pub async fn update_instance_jvm(
    app: tauri::AppHandle,
    instance_id: String,
    memory_mb: i64,
    gc: String,
    always_pre_touch: bool,
    custom_args: String,
    memory_mode: Option<String>,
) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;
    let service = agora_game_minecraft::instance_service::InstanceService::new(ctx);
    service.update_jvm(
        &instance_id,
        memory_mb,
        &gc,
        always_pre_touch,
        &custom_args,
        memory_mode.as_deref().unwrap_or("manual"),
    )
}

#[tauri::command]
pub async fn recommend_instance_memory(
    app: tauri::AppHandle,
    instance_id: String,
) -> LauncherResult<agora_game_minecraft::memory_recommendation::MemoryRecommendation> {
    let ctx = crate::core_context(&app)?;
    agora_game_minecraft::instance_service::InstanceService::new(ctx)
        .memory_recommendation(&instance_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panic while the cancellation map is held must not turn the guard's
    /// `Drop` into a second panic: that is an abort, not a failed command.
    #[test]
    fn dropping_the_cancel_guard_survives_a_poisoned_map() {
        let (operation_id, _flag) = register_java_runtime_cancel("poisoned-cancel-test");
        let guard = CancelGuard::new(&operation_id);

        // Leave the map poisoned, as a panic inside another command would.
        let poisoned = std::thread::spawn(|| {
            let _held = JAVA_RUNTIME_CANCELLATIONS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            panic!("leave the cancellation map poisoned");
        })
        .join();
        assert!(poisoned.is_err(), "the helper thread should have panicked");
        assert!(
            JAVA_RUNTIME_CANCELLATIONS.lock().is_err(),
            "the map should be poisoned"
        );

        drop(guard);

        let map = JAVA_RUNTIME_CANCELLATIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(
            !map.contains_key(&operation_id),
            "the guard must still remove its entry"
        );
    }
}
