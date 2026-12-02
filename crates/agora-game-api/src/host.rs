use crate::{
    GameHttp, GamePath, HostNetworkGate, InstallId, LaunchNetworkPolicy, LayerId, LoadOrder, ToolId,
};
use serde::{Deserialize, Serialize};
use std::{any::Any, collections::BTreeMap, future::Future, path::Path, pin::Pin, time::Duration};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct GameError {
    pub code: String,
    pub message: String,
}

pub type GameResult<T> = Result<T, GameError>;
/// Object-safe async operations without tying packages to Tokio or async-trait.
pub type GameFuture<'a, T> = Pin<Box<dyn Future<Output = GameResult<T>> + Send + 'a>>;

/// Core-owned services available to a game package.
pub trait GameHost: Send + Sync {
    fn http(&self) -> &dyn GameHttp;
    fn outbound_gate(&self) -> &dyn HostNetworkGate;
    fn launch_network_policy(&self) -> GameResult<LaunchNetworkPolicy>;

    fn admit_major_action(&self) -> GameResult<()>;
    fn get_setting(&self, key: &str) -> GameResult<Option<serde_json::Value>>;
    fn set_setting(&self, key: &str, value: &serde_json::Value) -> GameResult<()>;
    fn get_bool_setting(&self, key: &str, default: bool) -> GameResult<bool>;
    fn reduced_security_enabled(&self) -> bool;

    fn shared_copy_exists(&self) -> (bool, bool);
    fn capture_shared_settings(&self, game_dir: &Path, sharing: SharedSettings) -> Vec<String>;
    fn apply_shared_settings(&self, game_dir: &Path, sharing: SharedSettings) -> Vec<String>;

    /// An advisory probe. Idle is a point-in-time observation, not permission to mutate.
    fn instance_liveness(&self, instance_id: &str) -> Liveness;
    /// Check the launch lease and clear a stale record under the verified instance lock.
    fn instance_idle_holding(&self, guard: &dyn HostLockGuard, instance_id: &str)
        -> GameResult<()>;
    /// Compatibility for starting a bisect, which has historically checked and cleaned up
    /// its lease without first taking a lock. New writers must use a guarded operation.
    fn legacy_instance_lease_idle(&self, instance_id: &str) -> GameResult<()>;

    fn lock(&self, resource: HostLock, operation: &str) -> GameResult<Box<dyn HostLockGuard>>;
    fn lock_with_timeout(
        &self,
        resource: HostLock,
        operation: &str,
        timeout: Duration,
    ) -> GameResult<Box<dyn HostLockGuard>>;
    fn lock_async<'a>(
        &'a self,
        resource: HostLock,
        operation: &'a str,
    ) -> GameFuture<'a, Box<dyn HostLockGuard>>;
    fn lock_with_timeout_async<'a>(
        &'a self,
        resource: HostLock,
        operation: &'a str,
        timeout: Duration,
    ) -> GameFuture<'a, Box<dyn HostLockGuard>>;
    fn wait_instance_locations(&self, operation: &str) -> GameResult<Box<dyn HostLockGuard>>;
    fn record_instance_change(&self, instance_id: &str, operation: &str);

    fn emit_event(&self, event: HostEvent);
    fn report_progress(&self, event: ProgressEvent);

    /// Publish before spawning, while holding the instance lock.
    fn publish_starting(&self, instance_id: &str) -> GameResult<String>;
    /// Publish a running lease. A missing identity leaves the lease unverifiable.
    fn publish_running(
        &self,
        instance_id: &str,
        generation: &str,
        identity: Option<ProcessIdentity>,
    ) -> GameResult<()>;
    fn clear_runtime_lease(&self, instance_id: &str, generation: Option<&str>) -> GameResult<()>;
    fn clear_runtime_after_child_exit(
        &self,
        instance_id: &str,
        generation: &str,
        pid: u32,
    ) -> GameResult<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    Idle,
    Busy(String),
    CantTell(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostLock {
    Instance(String),
    InstanceLocations,
    LoaderInstall,
    JavaMajor(u32),
    Materialization,
}

/// The exclusive lock remains held until this guard is dropped.
pub trait HostLockGuard: Send {
    fn as_any(&self) -> &dyn Any;
}

pub const SHARE_OPTIONS_KEY: &str = "agora_share_options";
pub const SHARE_SERVERS_KEY: &str = "agora_share_servers";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedSettings {
    pub options: bool,
    pub servers: bool,
}

impl SharedSettings {
    pub fn from_preferences(preferences: &serde_json::Value) -> Self {
        let enabled = |key| {
            preferences
                .get(key)
                .and_then(|value| value.as_bool())
                .unwrap_or(false)
        };
        Self {
            options: enabled(SHARE_OPTIONS_KEY),
            servers: enabled(SHARE_SERVERS_KEY),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadRequest {
    pub url: String,
    pub sha256: Option<String>,
    /// Host interprets the purpose against policy, never as a grant itself.
    pub purpose: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadedArtifact {
    pub id: String,
    pub sha256: String,
    pub source_hash_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallReadRequest {
    pub install: InstallId,
    pub path: crate::RelPath,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactReadRequest {
    pub artifact: String,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveRequest {
    pub artifact: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedArchive {
    pub content: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FomodRequest {
    pub content: String,
    /// Saved choices for deterministic replay. None asks the host's own UI.
    pub choices: Option<BTreeMap<String, Vec<String>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FomodResult {
    pub content: String,
    pub choices: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortLoadOrderRequest {
    pub engine: String,
    pub order: LoadOrder,
    pub roots: Vec<GamePath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRunRequest {
    pub instance: String,
    /// Host resolves a registered definition; no arbitrary executable here.
    pub tool: ToolId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRunResult {
    pub run: String,
    pub generated_layer: LayerId,
    pub input_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameEvent {
    pub name: String,
    pub fields: BTreeMap<String, String>,
}

/// OS identity captured for a spawned process.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    /// The process start time reported by the OS (seconds since epoch).
    pub start_time: u64,
    /// Resolved path of the executable, when the OS provides it.
    pub expected_exe: Option<String>,
    /// The name of the job object the launch put this process in (Windows), when it made one.
    /// Everything the process starts belongs to the same job, so a later Stop can end the whole
    /// group even after this process has exited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
}

/// An opaque, transport-safe operation identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OperationId(pub String);

impl OperationId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

// ---------------------------------------------------------------------------
// Progress events (merged model)
// ---------------------------------------------------------------------------

/// Phase of a multi-step operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProgressPhase {
    Resolving,
    Staging,
    Verifying,
    Snapshotting,
    Applying,
    Cleaning,
    HealthScan,
    Downloading,
    Extracting,
    Installing,
    Done,
    Failed,
    Cancelled,
    Idle,
}

/// Serializable progress event emitted during long-running operations.
///
/// Carries fields from both the original event_sink model (operation_id,
/// sub_label, progress fraction) and the install_pipeline model (plan_id,
/// step/total steps, bytes). Optional fields are `None` when not relevant
/// for the current phase.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressEvent {
    /// The operation this event belongs to (event_sink model).
    pub operation_id: OperationId,
    /// Current phase of the operation.
    pub phase: ProgressPhase,
    /// Human-readable label (e.g. "Downloading Sodium 0.5.8").
    pub message: String,
    /// Optional progress fraction (0.0 — 1.0, event_sink model).
    pub progress: Option<f64>,
    /// Optional sub-operation label (event_sink model).
    pub sub_label: Option<String>,
    /// Install-plan ID (install_pipeline model).
    pub plan_id: Option<String>,
    /// Current step number in multi-step plan (install_pipeline model).
    pub step: Option<u32>,
    /// Total steps in multi-step plan (install_pipeline model).
    pub total_steps: Option<u32>,
    /// Bytes downloaded so far (install_pipeline model).
    pub bytes_downloaded: Option<u64>,
    /// Total bytes to download (install_pipeline model).
    pub bytes_total: Option<u64>,
}

impl ProgressEvent {
    /// Create a minimal progress event with only operation_id, phase, and message.
    pub fn new(
        operation_id: OperationId,
        phase: ProgressPhase,
        message: impl Into<String>,
    ) -> Self {
        Self {
            operation_id,
            phase,
            message: message.into(),
            progress: None,
            sub_label: None,
            plan_id: None,
            step: None,
            total_steps: None,
            bytes_downloaded: None,
            bytes_total: None,
        }
    }

    pub fn with_progress(mut self, progress: f64) -> Self {
        self.progress = Some(progress.clamp(0.0, 1.0));
        self
    }

    pub fn with_sub_label(mut self, label: impl Into<String>) -> Self {
        self.sub_label = Some(label.into());
        self
    }

    pub fn with_plan(mut self, plan_id: impl Into<String>, step: u32, total_steps: u32) -> Self {
        self.plan_id = Some(plan_id.into());
        self.step = Some(step);
        self.total_steps = Some(total_steps);
        self
    }

    pub fn with_bytes(mut self, downloaded: u64, total: u64) -> Self {
        self.bytes_downloaded = Some(downloaded);
        self.bytes_total = Some(total);
        self
    }
}

// ---------------------------------------------------------------------------
// Core events (notifications, not progress)
// ---------------------------------------------------------------------------

/// Notifications forwarded to the host event sink.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HostEvent {
    RegistrySync {
        status: EventStatus,
        message: String,
        new_tag: Option<String>,
    },
    Launch {
        operation_id: OperationId,
        instance_id: String,
        status: EventStatus,
        pid: Option<u32>,
    },
    Instance {
        operation_id: OperationId,
        instance_id: String,
        status: EventStatus,
        message: String,
    },
    ModOperation {
        operation_id: OperationId,
        instance_id: String,
        action: ModAction,
        status: EventStatus,
        message: String,
    },
    JavaRuntime {
        major: u32,
        status: EventStatus,
        message: String,
    },
    Warning {
        message: String,
        details: Option<String>,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventStatus {
    Started,
    Progress,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModAction {
    Install,
    Update,
    Remove,
    Disable,
    Enable,
}
