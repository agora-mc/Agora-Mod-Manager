//! The game API's entry point to the core services owned by this context.

use crate::ctx::CoreContext;
use crate::error::{LauncherError, LauncherResult};
use crate::instance_runtime::{self, Liveness as CoreLiveness};
use crate::lock_manager::{LockGuard, LockProbe, LockResource};
use crate::{settings, shared_settings};
use agora_game_api::{
    GameError, GameFuture, GameHost, GameResult, HostEvent, HostLock, HostLockGuard, Liveness,
    ProcessIdentity, ProgressEvent, SharedSettings,
};
use std::{any::Any, path::Path, time::Duration};

mod network;
pub use network::*;

fn host_error(error: LauncherError) -> GameError {
    GameError {
        code: error.code(),
        message: error.to_string(),
    }
}

impl From<HostLock> for LockResource {
    fn from(resource: HostLock) -> Self {
        match resource {
            HostLock::Instance(id) => Self::Instance(id),
            HostLock::InstanceLocations => Self::InstanceLocations,
            HostLock::LoaderInstall => Self::LoaderInstall,
            HostLock::JavaMajor(major) => Self::JavaMajor(major),
            HostLock::Materialization => Self::Materialization,
        }
    }
}

impl HostLockGuard for LockGuard {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn host_guard(result: LauncherResult<LockGuard>) -> GameResult<Box<dyn HostLockGuard>> {
    result
        .map(|guard| Box::new(guard) as Box<dyn HostLockGuard>)
        .map_err(host_error)
}

impl GameHost for CoreContext {
    fn http(&self) -> &dyn agora_game_api::GameHttp {
        &self.http_clients
    }

    fn outbound_gate(&self) -> &dyn agora_game_api::HostNetworkGate {
        self
    }

    fn launch_network_policy(&self) -> GameResult<agora_game_api::LaunchNetworkPolicy> {
        crate::network::NetworkPolicy::from_ctx(self)
            .map(|policy| policy.0)
            .map_err(host_error)
    }

    fn admit_major_action(&self) -> GameResult<()> {
        settings::admit_major_action(self).map_err(host_error)
    }

    fn get_setting(&self, key: &str) -> GameResult<Option<serde_json::Value>> {
        settings::SettingsService::new(self.clone())
            .get(key)
            .map_err(host_error)
    }

    fn set_setting(&self, key: &str, value: &serde_json::Value) -> GameResult<()> {
        settings::SettingsService::new(self.clone())
            .set(key, value)
            .map_err(host_error)
    }

    fn get_bool_setting(&self, key: &str, default: bool) -> GameResult<bool> {
        settings::SettingsService::new(self.clone())
            .get_bool_or(key, default)
            .map_err(host_error)
    }

    fn reduced_security_enabled(&self) -> bool {
        settings::reduced_security_enabled(self)
    }

    fn shared_copy_exists(&self) -> (bool, bool) {
        shared_settings::shared_copy_exists(self)
    }

    fn capture_shared_settings(&self, game_dir: &Path, sharing: SharedSettings) -> Vec<String> {
        shared_settings::capture_from(self, game_dir, sharing)
    }

    fn apply_shared_settings(&self, game_dir: &Path, sharing: SharedSettings) -> Vec<String> {
        shared_settings::apply(self, game_dir, sharing)
    }

    fn instance_liveness(&self, instance_id: &str) -> Liveness {
        match instance_runtime::liveness_answer(self, instance_id) {
            CoreLiveness::Busy(error) => Liveness::Busy(error.to_string()),
            CoreLiveness::CantTell(error) => Liveness::CantTell(error.to_string()),
            CoreLiveness::Free => {
                let resource = LockResource::Instance(instance_id.to_owned());
                match self.lock_manager.probe(&resource) {
                    LockProbe::Free => Liveness::Idle,
                    LockProbe::Held(Some(owner)) => Liveness::Busy(format!(
                        "The instance lock for '{instance_id}' is held (operation: {}).",
                        owner.operation
                    )),
                    LockProbe::Held(None) => {
                        Liveness::Busy(format!("The instance lock for '{instance_id}' is held."))
                    }
                    LockProbe::CantTell(reason) => Liveness::CantTell(reason),
                }
            }
        }
    }

    fn instance_idle_holding(
        &self,
        guard: &dyn HostLockGuard,
        instance_id: &str,
    ) -> GameResult<()> {
        let resource = LockResource::Instance(instance_id.to_owned());
        if !guard
            .as_any()
            .downcast_ref::<LockGuard>()
            .is_some_and(|lock| lock.is_for_in(&self.paths.locks_root(), &resource))
        {
            return Err(GameError {
                code: "ERR_INVALID_LOCK".into(),
                message: format!("Checking '{instance_id}' requires its instance lock."),
            });
        }
        instance_runtime::check_idle(
            &self.paths,
            instance_id,
            &instance_runtime::game_label(self, instance_id),
        )
        .map_err(host_error)
    }

    fn legacy_instance_lease_idle(&self, instance_id: &str) -> GameResult<()> {
        instance_runtime::check_idle(
            &self.paths,
            instance_id,
            &instance_runtime::game_label(self, instance_id),
        )
        .map_err(host_error)
    }

    fn lock(&self, resource: HostLock, operation: &str) -> GameResult<Box<dyn HostLockGuard>> {
        host_guard(self.lock_manager.acquire(resource.into(), operation))
    }

    fn lock_with_timeout(
        &self,
        resource: HostLock,
        operation: &str,
        timeout: Duration,
    ) -> GameResult<Box<dyn HostLockGuard>> {
        host_guard(self.lock_manager.acquire_with_timeout(
            resource.into(),
            operation,
            timeout,
            None,
        ))
    }

    fn lock_async<'a>(
        &'a self,
        resource: HostLock,
        operation: &'a str,
    ) -> GameFuture<'a, Box<dyn HostLockGuard>> {
        Box::pin(async move {
            host_guard(
                self.lock_manager
                    .acquire_async(resource.into(), operation)
                    .await,
            )
        })
    }

    fn lock_with_timeout_async<'a>(
        &'a self,
        resource: HostLock,
        operation: &'a str,
        timeout: Duration,
    ) -> GameFuture<'a, Box<dyn HostLockGuard>> {
        Box::pin(async move {
            host_guard(
                self.lock_manager
                    .acquire_with_timeout_async(resource.into(), operation, timeout, None)
                    .await,
            )
        })
    }

    fn wait_instance_locations(&self, operation: &str) -> GameResult<Box<dyn HostLockGuard>> {
        host_guard(self.lock_manager.wait_instance_locations(operation))
    }

    fn record_instance_change(&self, instance_id: &str, operation: &str) {
        self.lock_manager
            .record_instance_change(instance_id, operation);
    }

    fn emit_event(&self, event: HostEvent) {
        self.event_sink.emit(event);
    }

    fn report_progress(&self, event: ProgressEvent) {
        self.progress_sink.report(event);
    }

    fn publish_starting(&self, instance_id: &str) -> GameResult<String> {
        instance_runtime::publish_starting(&self.paths, instance_id).map_err(host_error)
    }

    fn publish_running(
        &self,
        instance_id: &str,
        generation: &str,
        identity: Option<ProcessIdentity>,
    ) -> GameResult<()> {
        match identity {
            Some(identity) => {
                instance_runtime::publish_running(&self.paths, instance_id, generation, identity)
            }
            None => {
                instance_runtime::publish_running_unverified(&self.paths, instance_id, generation)
            }
        }
        .map_err(host_error)
    }

    fn clear_runtime_lease(&self, instance_id: &str, generation: Option<&str>) -> GameResult<()> {
        instance_runtime::clear(&self.paths, instance_id, generation).map_err(host_error)
    }

    fn clear_runtime_after_child_exit(
        &self,
        instance_id: &str,
        generation: &str,
        pid: u32,
    ) -> GameResult<()> {
        instance_runtime::clear_after_child_exit(&self.paths, instance_id, generation, pid)
            .map_err(host_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_sink::{CollectingEventSink, CollectingProgressSink};
    use agora_game_api::{OperationId, ProgressPhase};
    use serde_json::json;
    use std::{fs, sync::Arc};

    fn context() -> (tempfile::TempDir, CoreContext) {
        let root = tempfile::tempdir().unwrap();
        let ctx = CoreContext::for_testing(root.path().to_path_buf());
        crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        (root, ctx)
    }

    fn assert_same_error(before: LauncherError, host_error: GameError, code: &str) {
        assert_eq!(before.code(), code);
        assert_eq!(host_error.code, before.code());
        assert_eq!(host_error.message, before.to_string());
        assert_eq!(
            serde_json::to_vec(&LauncherError::from(host_error)).unwrap(),
            serde_json::to_vec(&before).unwrap()
        );
    }

    #[test]
    fn admission_refreshes_settings_with_lockdown_enabled() {
        let (_root, ctx) = context();
        let host: &dyn GameHost = &ctx;
        host.set_setting("network_lockdown_enabled", &json!(true))
            .unwrap();
        assert!(ctx
            .settings_cache
            .load(&settings::SettingsReads::of(&ctx))
            .unwrap()
            .lockdown_denies_network()
            .unwrap());
        assert!(settings::admit_major_action(&ctx).is_ok());
        assert!(host.admit_major_action().is_ok());

        let missing_root = tempfile::tempdir().unwrap();
        let missing = CoreContext::for_testing(missing_root.path().to_path_buf());
        assert_same_error(
            settings::admit_major_action(&missing).unwrap_err(),
            missing.admit_major_action().unwrap_err(),
            "ERR_NETWORK_SETTINGS_UNREADABLE",
        );
    }

    #[test]
    fn settings_round_trip_and_errors_match_the_settings_service() {
        let (_root, ctx) = context();
        let settings = settings::SettingsService::new(ctx.clone());
        let key = settings::REDUCED_SECURITY_SETTING;
        ctx.set_setting(key, &json!(true)).unwrap();
        assert_eq!(ctx.get_setting(key).unwrap(), settings.get(key).unwrap());
        assert!(ctx.reduced_security_enabled());
        settings.set(key, &json!(false)).unwrap();
        assert_eq!(ctx.get_setting(key).unwrap(), Some(json!(false)));
        assert!(!ctx.reduced_security_enabled());
        assert!(ctx.get_bool_setting("unknown_bool", true).unwrap());

        for (key, code) in [
            (key, "ERR_SETTING_INVALID"),
            ("unknown", "ERR_SETTING_UNKNOWN"),
        ] {
            let value = json!({"unexpected": 1});
            assert_same_error(
                settings.set(key, &value).unwrap_err(),
                ctx.set_setting(key, &value).unwrap_err(),
                code,
            );
        }
        ctx.test_seams.set_db_open_hook(Some(Arc::new(|_| {
            anyhow::bail!("settings database unavailable")
        })));
        assert_same_error(
            settings.get(key).unwrap_err(),
            ctx.get_setting(key).unwrap_err(),
            "ERR_LOCAL_STATE_FAILED",
        );
        assert_eq!(ctx.test_seams.db_open_hits(), 2);
    }

    #[test]
    fn liveness_reports_lock_contention_and_drop_releases_it() {
        let (_root, ctx) = context();
        assert_eq!(ctx.instance_liveness("demo"), Liveness::Idle);
        let resource = HostLock::Instance("demo".into());
        let held = ctx.lock(resource.clone(), "holding for test").unwrap();
        assert!(matches!(ctx.instance_liveness("demo"), Liveness::Busy(_)));
        let before = ctx
            .lock_manager
            .acquire_with_timeout(resource.clone().into(), "test", Duration::ZERO, None)
            .err()
            .unwrap();
        let after = ctx
            .lock_with_timeout(resource.clone(), "test", Duration::ZERO)
            .err()
            .unwrap();
        assert_same_error(before, after, "ERR_LOCK_TIMEOUT");
        drop(held);
        assert_eq!(ctx.instance_liveness("demo"), Liveness::Idle);
        assert!(ctx
            .lock_with_timeout(resource, "test", Duration::ZERO)
            .is_ok());
    }

    #[test]
    fn liveness_preserves_unreadable_starting_and_live_lease_errors() {
        let (_root, ctx) = context();
        let instance = "demo";
        let guard = ctx
            .lock(HostLock::Instance(instance.into()), "test")
            .unwrap();
        let lease_path = ctx
            .paths
            .instance_lock(instance)
            .unwrap()
            .with_extension("runtime.json");
        fs::create_dir(&lease_path).unwrap();
        assert!(matches!(
            ctx.instance_liveness(instance),
            Liveness::CantTell(_)
        ));
        assert_same_error(
            instance_runtime::check_idle(
                &ctx.paths,
                instance,
                &instance_runtime::game_label(&ctx, instance),
            )
            .unwrap_err(),
            ctx.instance_idle_holding(guard.as_ref(), instance)
                .unwrap_err(),
            "ERR_RUNTIME_LEASE_UNREADABLE",
        );
        fs::remove_dir(&lease_path).unwrap();
        let generation = ctx.publish_starting(instance).unwrap();
        assert!(matches!(
            ctx.instance_liveness(instance),
            Liveness::CantTell(_)
        ));
        assert_same_error(
            instance_runtime::check_idle(
                &ctx.paths,
                instance,
                &instance_runtime::game_label(&ctx, instance),
            )
            .unwrap_err(),
            ctx.instance_idle_holding(guard.as_ref(), instance)
                .unwrap_err(),
            "ERR_INSTANCE_LAUNCH_INDETERMINATE",
        );
        let identity = crate::process_identity::capture(std::process::id()).unwrap();
        ctx.publish_running(instance, &generation, Some(identity.clone()))
            .unwrap();
        assert!(matches!(ctx.instance_liveness(instance), Liveness::Busy(_)));
        assert_same_error(
            instance_runtime::check_idle(
                &ctx.paths,
                instance,
                &instance_runtime::game_label(&ctx, instance),
            )
            .unwrap_err(),
            ctx.instance_idle_holding(guard.as_ref(), instance)
                .unwrap_err(),
            "ERR_INSTANCE_RUNNING",
        );
        // A different nonzero start time proves this PID is not the recorded process.
        let stale = ProcessIdentity {
            start_time: identity.start_time + 1,
            ..identity
        };
        ctx.publish_running(instance, &generation, Some(stale))
            .unwrap();
        assert!(matches!(ctx.instance_liveness(instance), Liveness::Busy(_)));
        assert!(lease_path.is_file());
        ctx.instance_idle_holding(guard.as_ref(), instance).unwrap();
        assert!(!lease_path.exists());
    }

    #[test]
    fn liveness_rejects_guards_from_other_instances_or_data_roots() {
        struct ForeignGuard;
        impl HostLockGuard for ForeignGuard {
            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        let (_root, ctx) = context();
        let (_other_root, other) = context();
        let wrong_instance = ctx
            .lock(HostLock::Instance("other".into()), "test")
            .unwrap();
        let wrong_root = other
            .lock(HostLock::Instance("demo".into()), "test")
            .unwrap();
        for guard in [wrong_instance.as_ref(), wrong_root.as_ref(), &ForeignGuard] {
            let error = ctx.instance_idle_holding(guard, "demo").unwrap_err();
            assert_eq!(error.code, "ERR_INVALID_LOCK");
        }
    }

    #[test]
    fn shared_settings_and_sink_payloads_reach_the_existing_services() {
        let (root, ctx) = context();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("options.txt"), "fov:0.5\n").unwrap();
        let sharing = SharedSettings {
            options: true,
            servers: false,
        };
        assert_eq!(ctx.shared_copy_exists(), (false, false));
        assert!(ctx.capture_shared_settings(&source, sharing).is_empty());
        assert_eq!(ctx.shared_copy_exists(), (true, false));
        assert!(ctx.apply_shared_settings(&target, sharing).is_empty());
        assert_eq!(
            fs::read_to_string(target.join("options.txt")).unwrap(),
            "fov:0.5\n"
        );

        let events = Arc::new(CollectingEventSink::new());
        let progress = Arc::new(CollectingProgressSink::new());
        let ctx = ctx
            .with_event_sink(events.clone())
            .with_progress_sink(progress.clone());
        let event = HostEvent::Warning {
            message: "warning".into(),
            details: None,
        };
        let report =
            ProgressEvent::new(OperationId::new("test"), ProgressPhase::Applying, "working")
                .with_progress(0.5)
                .with_plan("plan", 2, 4);
        let event_bytes = serde_json::to_vec(&event).unwrap();
        let report_bytes = serde_json::to_vec(&report).unwrap();
        ctx.emit_event(event);
        ctx.report_progress(report);
        assert_eq!(
            serde_json::to_vec(&events.events()[0]).unwrap(),
            event_bytes
        );
        assert_eq!(
            serde_json::to_vec(&progress.events()[0]).unwrap(),
            report_bytes
        );
    }
}
