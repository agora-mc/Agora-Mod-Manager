//! WebAssembly modules a plugin ships (MASTER_SPEC §30.13).
//!
//! A module is a WASI command: it reads its request from stdin and writes its
//! answer to stdout. This module owns the sandbox around it — a fresh staging
//! folder with read-only preopens, a memory cap, an epoch deadline, and
//! captured output — so `agora.wasm.run` needs no capability of its own.
//!
//! The module never gets a real instance, layer or game path. View mounts are
//! resolved by `GameReads` (the same merged view `game.readBytes` uses) and
//! hardlinked into a staging folder that is deleted when the run ends.

use agora_plugin_api::host::{
    validate_blob_key, GameReads, ScriptReadError, StageBudget, StageLimits, StoredBlobs,
};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use wasmtime::{
    Cache, CacheConfig, Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder,
    Trap,
};
use wasmtime_wasi::cli::StdinStream;
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

/// Memory a module gets unless the script asks for less.
pub const DEFAULT_MEMORY_LIMIT: u64 = 1024 * 1024 * 1024;
/// Wall-clock deadline a module gets unless the script asks for less.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// Most bytes one output stream may produce before the run fails.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
/// Largest module file Agora will read and compile.
pub const MAX_MODULE_BYTES: u64 = 64 * 1024 * 1024;
/// Most entries one module's table may hold.
///
/// A fixed small number rather than a share of the linear-memory cap: a
/// `funcref` entry is a pointer, so this is ~512 KiB on a 64-bit host, far
/// above the tens of entries a Rust module uses and small enough that a module
/// cannot turn `table.grow` or a huge declared table into host memory beyond
/// its cap. `StoreLimitsBuilder::table_elements` is documented at
/// <https://docs.rs/wasmtime/latest/wasmtime/struct.StoreLimitsBuilder.html#method.table_elements>.
const MAX_TABLE_ELEMENTS: usize = 65_536;

/// How often the epoch clock ticks. A module is stopped on the first tick
/// after its deadline, so this is also the deadline's granularity.
const EPOCH_TICK: Duration = Duration::from_millis(20);
const EPOCH_TICK_MILLIS: u64 = 20;

/// How many module compiles may run at once across the whole process.
///
/// A compile the deadline abandons keeps running on its blocking thread, so
/// without a cap a plugin could call a large module repeatedly with tiny
/// limits and pile up background compiles. Two at a time leaves a normal LOOT
/// run room to compile its module while still bounding that pile.
const MAX_CONCURRENT_COMPILES: usize = 2;

/// One engine per data root, or why it could not be built. A failure is kept for that root, so
/// every later call under it reports the refusal instead of running modules without the sandbox's
/// settings, while another data root in the same process still builds its own engine and cache.
static ENGINES: OnceLock<Mutex<HashMap<PathBuf, Result<Engine, String>>>> = OnceLock::new();
/// Whether the epoch ticker thread is running. A failed spawn leaves this
/// false, so the next module call tries again.
static TICKER_STARTED: Mutex<bool> = Mutex::new(false);
static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);
static COMPILE_SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();

/// The process-wide compile limit, shared by every plugin and every per-call
/// runtime.
fn compile_slots() -> Arc<Semaphore> {
    COMPILE_SLOTS
        .get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_COMPILES)))
        .clone()
}

/// Why a module run failed. `code` is a stable token; `message` is for a
/// plugin author and the plugin log.
#[derive(Debug, Clone)]
pub struct WasmError {
    pub code: &'static str,
    pub message: String,
}

impl WasmError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// What a finished run produced.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WasmRunResult {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_text: String,
    pub stderr_text: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOptions {
    #[serde(default)]
    stdin: Option<RawBytes>,
    #[serde(default)]
    mounts: Vec<RawMount>,
    #[serde(default)]
    limits: Option<RawLimits>,
    /// Leave the raw `stdout` and `stderr` byte arrays out of the answer, so a
    /// large text reply never has to cross the script boundary twice. The text
    /// fields are always present.
    #[serde(default)]
    text_only: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawBytes {
    Text(String),
    Bytes(Vec<u8>),
}

impl RawBytes {
    fn into_bytes(self) -> Vec<u8> {
        match self {
            RawBytes::Text(text) => text.into_bytes(),
            RawBytes::Bytes(bytes) => bytes,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMount {
    guest: String,
    #[serde(default)]
    view: Option<RawView>,
    #[serde(default)]
    files: Option<BTreeMap<String, RawBytes>>,
    #[serde(default)]
    stored: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawView {
    folder: String,
    #[serde(default)]
    patterns: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLimits {
    #[serde(default)]
    memory_bytes: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    mount_bytes: Option<u64>,
    #[serde(default)]
    mount_files: Option<u64>,
}

enum Mount {
    View {
        guest: String,
        folder: String,
        patterns: Vec<String>,
    },
    Files {
        guest: String,
        files: BTreeMap<String, Vec<u8>>,
    },
    Stored {
        guest: String,
        keys: Vec<String>,
    },
}

impl Mount {
    fn guest(&self) -> &str {
        match self {
            Mount::View { guest, .. }
            | Mount::Files { guest, .. }
            | Mount::Stored { guest, .. } => guest,
        }
    }
}

/// Run one module in its own thread and wait for it, never past its deadline.
///
/// The thread is deliberate: `wasmtime-wasi`'s synchronous preview 1 adapter
/// needs a Tokio runtime, and the plugin thread is already inside one. A fresh
/// thread also keeps a module panic from taking down the plugin's runtime.
/// A compile the deadline abandons keeps running in the background; see
/// [`run_inner`].
pub fn run(
    module: &str,
    package_root: &Path,
    data_root: &Path,
    options_json: &str,
    game_reads: Option<Arc<dyn GameReads>>,
    stored_blobs: Option<Arc<dyn StoredBlobs>>,
) -> Result<WasmRunResult, WasmError> {
    let module = module.to_string();
    let package_root = package_root.to_path_buf();
    let data_root = data_root.to_path_buf();
    let options_json = options_json.to_string();
    let handle = std::thread::Builder::new()
        .name("agora-wasm-run".into())
        .spawn(move || {
            run_inner(
                &module,
                &package_root,
                &data_root,
                &options_json,
                game_reads,
                stored_blobs,
                compile_slots(),
            )
        })
        .map_err(|e| WasmError::new("internal", format!("could not start a module runner: {e}")))?;
    handle
        .join()
        .map_err(|_| WasmError::new("internal", "the module runner panicked"))?
}

fn run_inner(
    module: &str,
    package_root: &Path,
    data_root: &Path,
    options_json: &str,
    game_reads: Option<Arc<dyn GameReads>>,
    stored_blobs: Option<Arc<dyn StoredBlobs>>,
    slots: Arc<Semaphore>,
) -> Result<WasmRunResult, WasmError> {
    // The deadline covers the whole run, not just the module's call. Work
    // before the module starts (staging, reading the file) spends it too.
    let started = Instant::now();
    let module_path = crate::modules::resolve_package_file(package_root, module)
        .map_err(|message| WasmError::new("not_found", message))?;
    let options: RawOptions = serde_json::from_str(options_json).map_err(|e| {
        WasmError::new(
            "invalid_arguments",
            format!("the module options are not valid: {e}"),
        )
    })?;
    let text_only = options.text_only.unwrap_or(false);
    let stdin = options.stdin.map(RawBytes::into_bytes).unwrap_or_default();
    let mounts = validate_mounts(options.mounts, game_reads.as_ref(), stored_blobs.as_ref())?;
    let (memory_limit, timeout, stage_limits) = limits(options.limits)?;
    // One allowance for every mount in this run. Its bytes stay inside the
    // sandbox, so they are not charged to the script's `game:read` budget.
    let stage_budget = StageBudget::default();

    let staging = StagingDir::create(data_root)?;
    let mut preopens = Vec::new();
    for (index, mount) in mounts.iter().enumerate() {
        let host_dir = staging.0.join(format!("mount-{index}"));
        std::fs::create_dir_all(&host_dir).map_err(|e| {
            WasmError::new("staging_failed", format!("could not stage a mount: {e}"))
        })?;
        let guest = mount.guest().to_string();
        match mount {
            Mount::View {
                folder, patterns, ..
            } => {
                let reads = game_reads.as_ref().ok_or_else(|| {
                    WasmError::new(
                        "capability_denied",
                        "a view mount needs `game:read` inside a hook bound to an instance",
                    )
                })?;
                reads
                    .stage_view(folder, patterns, &host_dir, &stage_limits, &stage_budget)
                    .map_err(|error| mount_error(&guest, error))?;
            }
            Mount::Stored { keys, .. } => {
                let blobs = stored_blobs.as_ref().ok_or_else(|| {
                    WasmError::new(
                        "capability_denied",
                        "a stored mount needs a plugin blob store",
                    )
                })?;
                for key in keys {
                    let dest = host_dir.join(key);
                    blobs
                        .stage(key, &dest, &stage_limits, &stage_budget)
                        .map_err(|error| mount_error(&guest, error))?;
                }
            }
            Mount::Files { files, .. } => {
                for (name, bytes) in files {
                    stage_budget
                        .spend(&stage_limits, bytes.len() as u64)
                        .map_err(|error| mount_error(&guest, error))?;
                    let dest = name
                        .split('/')
                        .fold(host_dir.clone(), |path, part| path.join(part));
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            WasmError::new(
                                "staging_failed",
                                format!("mount `{guest}`: could not stage `{name}`: {e}"),
                            )
                        })?;
                    }
                    std::fs::write(&dest, bytes).map_err(|e| {
                        WasmError::new(
                            "staging_failed",
                            format!("mount `{guest}`: could not stage `{name}`: {e}"),
                        )
                    })?;
                }
            }
        }
        preopens.push((host_dir, guest));
    }

    let wasm = read_module(&module_path, module)?;

    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(timeout_error(timeout));
    }

    // Run on a current-thread runtime so the wall-clock deadline can drop an
    // in-flight host call. The outer thread already isolates this from the
    // plugin runtime, so creating a runtime here cannot nest one.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| {
            WasmError::new("internal", format!("could not start a module runtime: {e}"))
        })?;
    let outcome = runtime.block_on(execute(
        &wasm,
        module,
        MemoryInputPipe::new(stdin),
        preopens,
        memory_limit,
        timeout,
        remaining,
        data_root,
        slots,
        text_only,
    ));
    // Dropping a runtime waits for its `spawn_blocking` tasks. A compile the
    // deadline abandoned must not hold the call open, so shut the runtime down
    // in the background: the compile keeps running on its blocking thread until
    // it finishes, but the caller gets its timeout at the deadline.
    runtime.shutdown_background();
    outcome
}

/// Read a module file, refusing anything larger than [`MAX_MODULE_BYTES`].
fn read_module(module_path: &Path, module: &str) -> Result<Vec<u8>, WasmError> {
    let metadata = std::fs::metadata(module_path)
        .map_err(|e| WasmError::new("not_found", format!("could not read `{module}`: {e}")))?;
    if metadata.len() > MAX_MODULE_BYTES {
        return Err(module_too_large(module, metadata.len()));
    }
    let file = std::fs::File::open(module_path)
        .map_err(|e| WasmError::new("not_found", format!("could not read `{module}`: {e}")))?;
    let mut wasm = Vec::with_capacity(metadata.len() as usize);
    // Also bound the read, in case the file grows between the metadata and it.
    file.take(MAX_MODULE_BYTES + 1)
        .read_to_end(&mut wasm)
        .map_err(|e| WasmError::new("not_found", format!("could not read `{module}`: {e}")))?;
    if wasm.len() as u64 > MAX_MODULE_BYTES {
        return Err(module_too_large(module, wasm.len() as u64));
    }
    Ok(wasm)
}

fn module_too_large(module: &str, bytes: u64) -> WasmError {
    WasmError::new(
        "module_too_large",
        format!("`{module}` is {bytes} bytes; a module may be at most {MAX_MODULE_BYTES}"),
    )
}

/// A staging failure as the script sees it: it names the guest mount.
fn mount_error(guest: &str, error: ScriptReadError) -> WasmError {
    WasmError::new(
        "staging_failed",
        format!("mount `{guest}`: {}", error.message),
    )
}

/// The async half of [`run_inner`].
///
/// Compilation and execution share one wall-clock deadline. Compilation runs
/// on a blocking thread so the deadline can abandon it (the compile cache makes
/// a repeat cheap), and the call itself runs under `timeout_at`, which drops
/// the in-flight future — including a host call such as `poll_oneoff` or a
/// blocked `fd_read` — instead of waiting for it.
///
/// An abandoned compile cannot be cancelled; it runs to completion on its
/// blocking thread. [`run_inner`] shuts the runtime down in the background so
/// that work never delays the caller past the deadline.
#[allow(clippy::too_many_arguments)]
async fn execute<S: StdinStream + 'static>(
    wasm: &[u8],
    module_arg: &str,
    stdin: S,
    preopens: Vec<(PathBuf, String)>,
    memory_limit: u64,
    timeout: Duration,
    remaining: Duration,
    data_root: &Path,
    slots: Arc<Semaphore>,
    text_only: bool,
) -> Result<WasmRunResult, WasmError> {
    let engine = engine(data_root)?;
    start_ticker()?;
    let deadline = tokio::time::Instant::now() + remaining;

    // Wait for a compile slot inside the same deadline as the run. A call that
    // cannot get one is told why rather than being mistaken for a slow module.
    let permit = tokio::time::timeout_at(deadline, slots.acquire_owned())
        .await
        .map_err(|_| busy_compile_error(timeout))?
        .map_err(|e| {
            WasmError::new(
                "internal",
                format!("the module compiler slot was closed: {e}"),
            )
        })?;

    let engine_for_compile = engine.clone();
    let wasm_for_compile = wasm.to_vec();
    let compiled = tokio::time::timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || {
            // Held by the compile itself, so an abandoned compile keeps its
            // slot until it really finishes, even after its runtime is gone.
            let _permit = permit;
            Module::new(&engine_for_compile, &wasm_for_compile)
        }),
    )
    .await
    .map_err(|_| timeout_error(timeout))?
    .map_err(|e| {
        WasmError::new(
            "internal",
            format!("the module compiler did not finish: {e}"),
        )
    })?;
    let module = compiled.map_err(|e| {
        WasmError::new(
            "module_invalid",
            format!("the module could not be loaded: {e}"),
        )
    })?;

    let stdout_pipe = MemoryOutputPipe::new(MAX_OUTPUT_BYTES + 1);
    let stderr_pipe = MemoryOutputPipe::new(MAX_OUTPUT_BYTES + 1);

    let mut builder = WasiCtxBuilder::new();
    builder.stdin(stdin);
    builder.stdout(stdout_pipe.clone());
    builder.stderr(stderr_pipe.clone());
    builder.arg(module_arg);
    for (host_dir, guest) in &preopens {
        builder
            .preopened_dir(host_dir, guest, FsPerms::ReadOnly)
            .map_err(|e| {
                WasmError::new(
                    "staging_failed",
                    format!("could not open the mount at `{guest}`: {e}"),
                )
            })?;
    }

    let mut linker: Linker<WasmState> = Linker::new(&engine);
    p1::add_to_linker_async(&mut linker, |state| &mut state.wasi).map_err(|e| {
        WasmError::new(
            "internal",
            format!("could not wire the module's sandbox: {e}"),
        )
    })?;

    // Every limit below is documented on `StoreLimitsBuilder`:
    // - memory_size: #method.memory_size (linear-memory bytes)
    // - memories: #method.memories (this module declares one, and
    //   `wasm_multi_memory` is off)
    // - tables: #method.tables (a core module may declare one)
    // - table_elements: #method.table_elements (see `MAX_TABLE_ELEMENTS`)
    // - instances: #method.instances (a core module cannot instantiate others)
    // <https://docs.rs/wasmtime/latest/wasmtime/struct.StoreLimitsBuilder.html>
    let state = WasmState {
        wasi: builder.build_p1(),
        limits: StoreLimitsBuilder::new()
            .memory_size(memory_limit as usize)
            .memories(1)
            .tables(1)
            .table_elements(MAX_TABLE_ELEMENTS)
            .instances(1)
            .trap_on_grow_failure(true)
            .build(),
    };
    let mut store = Store::new(&engine, state);
    store.limiter(|state| &mut state.limits);

    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(timeout_error(timeout));
    }
    // The epoch covers wasm that never yields; the deadline above covers host
    // calls. Both start from what compilation left rather than from the full
    // timeout.
    let ticks = remaining
        .as_millis()
        .div_ceil(EPOCH_TICK_MILLIS as u128)
        .max(1) as u64;
    store.set_epoch_deadline(ticks);

    let outcome = tokio::time::timeout_at(deadline, call_start(&mut store, &linker, &module)).await;
    let stdout = stdout_pipe.contents().to_vec();
    let stderr = stderr_pipe.contents().to_vec();
    if stdout.len() > MAX_OUTPUT_BYTES || stderr.len() > MAX_OUTPUT_BYTES {
        return Err(WasmError::new(
            "output_too_large",
            format!(
                "the module wrote more than {} bytes to stdout or stderr",
                MAX_OUTPUT_BYTES
            ),
        ));
    }
    let outcome = match outcome {
        Err(_) => return Err(timeout_error(timeout)),
        Ok(Err(error)) => return Err(error),
        Ok(Ok(result)) => result,
    };

    let exit_code = match outcome {
        Ok(()) => 0,
        Err(error) => {
            if let Some(exit) = error.downcast_ref::<wasmtime_wasi::I32Exit>() {
                exit.0
            } else if error.downcast_ref::<Trap>() == Some(&Trap::Interrupt) {
                return Err(timeout_error(timeout));
            } else {
                return Err(WasmError::new(
                    "module_trap",
                    format!("the module stopped with an error: {error}"),
                ));
            }
        }
    };

    let stdout_text = String::from_utf8_lossy(&stdout).into_owned();
    let stderr_text = String::from_utf8_lossy(&stderr).into_owned();
    let (stdout, stderr) = if text_only {
        (Vec::new(), Vec::new())
    } else {
        (stdout, stderr)
    };
    Ok(WasmRunResult {
        exit_code,
        stdout_text,
        stderr_text,
        stdout,
        stderr,
    })
}

async fn call_start(
    store: &mut Store<WasmState>,
    linker: &Linker<WasmState>,
    module: &Module,
) -> Result<wasmtime::Result<()>, WasmError> {
    let instance = linker
        .instantiate_async(&mut *store, module)
        .await
        .map_err(|e| {
            WasmError::new("module_invalid", format!("the module could not start: {e}"))
        })?;
    let start = instance
        .get_typed_func::<(), ()>(&mut *store, "_start")
        .map_err(|_| {
            WasmError::new(
                "module_invalid",
                "the module has no `_start`; a module must be a WASI command",
            )
        })?;
    Ok(start.call_async(&mut *store, ()).await)
}

fn timeout_error(timeout: Duration) -> WasmError {
    WasmError::new(
        "timeout",
        format!(
            "the module did not finish within {} ms and was stopped",
            timeout.as_millis()
        ),
    )
}

/// The deadline passed while the call was waiting for a compile slot. This is
/// a timeout, but saying it was a slow module would be wrong.
fn busy_compile_error(timeout: Duration) -> WasmError {
    WasmError::new(
        "timeout",
        format!(
            "the module could not start within {} ms because too many other modules were already compiling",
            timeout.as_millis()
        ),
    )
}

struct WasmState {
    wasi: WasiP1Ctx,
    limits: StoreLimits,
}

/// Delete a run's staging folder however the run ends.
struct StagingDir(PathBuf);

impl StagingDir {
    fn create(data_root: &Path) -> Result<Self, WasmError> {
        let root = data_root.join("staging");
        std::fs::create_dir_all(&root).map_err(|e| {
            WasmError::new(
                "staging_failed",
                format!("could not create the module staging area: {e}"),
            )
        })?;
        let id = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!("wasm-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&path).map_err(|e| {
            WasmError::new(
                "staging_failed",
                format!("could not create a staging folder for the module: {e}"),
            )
        })?;
        Ok(Self(path))
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The sandbox's engine settings: epoch interruption for deadlines, and every feature the sandbox
/// has no use for turned off.
fn hardened_config() -> Config {
    let mut config = Config::new();
    config.epoch_interruption(true);
    // The preview 1 adapter is built on the component model.
    config.wasm_component_model(true);
    // Features this sandbox has no use for are off; a module that
    // needs them is refused at load rather than given a way out.
    config.wasm_simd(false);
    config.wasm_relaxed_simd(false);
    config.wasm_memory64(false);
    config.wasm_multi_memory(false);
    config
}

/// Build the engine with the hardened settings, first with the compile cache and then, if that is
/// refused, without it. Never with other settings: an engine without epoch interruption would let a
/// module run past its deadline, so a failure here fails every module call instead.
fn build_engine(
    data_root: &Path,
    make: impl Fn(&Config) -> wasmtime::Result<Engine>,
) -> Result<Engine, String> {
    let mut config = hardened_config();
    let cache_dir = data_root.join("wasm-cache");
    let mut cached = false;
    if std::fs::create_dir_all(&cache_dir).is_ok() {
        let mut cache_config = CacheConfig::new();
        cache_config.with_directory(&cache_dir);
        if let Ok(cache) = Cache::new(cache_config) {
            config.cache(Some(cache));
            cached = true;
        }
    }
    match make(&config) {
        Ok(engine) => Ok(engine),
        Err(first) if cached => make(&hardened_config()).map_err(|second| {
            format!(
                "could not configure the WebAssembly engine: {second} (with the compile cache: {first})"
            )
        }),
        Err(first) => Err(format!("could not configure the WebAssembly engine: {first}")),
    }
}

fn engines() -> &'static Mutex<HashMap<PathBuf, Result<Engine, String>>> {
    ENGINES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn engine_key(data_root: &Path) -> PathBuf {
    std::path::absolute(data_root).unwrap_or_else(|_| data_root.to_path_buf())
}

fn engine_from(
    engines: &Mutex<HashMap<PathBuf, Result<Engine, String>>>,
    data_root: &Path,
    make: impl Fn(&Config) -> wasmtime::Result<Engine>,
) -> Result<Engine, WasmError> {
    let key = engine_key(data_root);
    {
        let map = engines.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&key) {
            return existing
                .clone()
                .map_err(|message| WasmError::new("internal", message));
        }
    }
    let built = build_engine(data_root, make);
    let mut map = engines.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert(built)
        .clone()
        .map_err(|message| WasmError::new("internal", message))
}

fn engine(data_root: &Path) -> Result<Engine, WasmError> {
    engine_from(engines(), data_root, Engine::new)
}

/// Make sure the epoch ticker is running, or say why it is not: a module run
/// without it never reaches its deadline.
fn start_ticker() -> Result<(), WasmError> {
    start_ticker_once(&TICKER_STARTED, spawn_ticker)
}

/// The bookkeeping behind [`start_ticker`], with the spawn injected so a test
/// can see what a failure does. Only a successful spawn is recorded, so a
/// failure here does not leave every later module without a deadline; the next
/// call tries again.
fn start_ticker_once(
    started: &Mutex<bool>,
    spawn: impl FnOnce() -> std::io::Result<()>,
) -> Result<(), WasmError> {
    let mut started = started.lock().unwrap_or_else(|e| e.into_inner());
    if *started {
        return Ok(());
    }
    spawn().map_err(|e| {
        WasmError::new(
            "internal",
            format!("the module deadline clock could not start: {e}"),
        )
    })?;
    *started = true;
    Ok(())
}

/// Epoch interruption needs something to advance the clock. One thread for the
/// process is enough; it costs a sleep and an atomic add per tick per live engine.
fn spawn_ticker() -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("agora-wasm-epoch".into())
        .spawn(move || loop {
            std::thread::sleep(EPOCH_TICK);
            let map = engines().lock().unwrap_or_else(|e| e.into_inner());
            for engine in map.values().flatten() {
                engine.increment_epoch();
            }
        })
        .map(|_| ())
}

fn limits(raw: Option<RawLimits>) -> Result<(u64, Duration, StageLimits), WasmError> {
    let raw = raw.unwrap_or(RawLimits {
        memory_bytes: None,
        timeout_ms: None,
        mount_bytes: None,
        mount_files: None,
    });
    let memory = raw.memory_bytes.unwrap_or(DEFAULT_MEMORY_LIMIT);
    if memory > DEFAULT_MEMORY_LIMIT {
        return Err(WasmError::new(
            "invalid_arguments",
            format!("a script may lower the module's memory limit, not raise it above {DEFAULT_MEMORY_LIMIT} bytes"),
        ));
    }
    if memory == 0 {
        return Err(WasmError::new(
            "invalid_arguments",
            "a module needs some memory",
        ));
    }
    let timeout_ms = raw.timeout_ms.unwrap_or(DEFAULT_TIMEOUT.as_millis() as u64);
    if timeout_ms > DEFAULT_TIMEOUT.as_millis() as u64 {
        return Err(WasmError::new(
            "invalid_arguments",
            format!(
                "a script may lower the module's time limit, not raise it above {} ms",
                DEFAULT_TIMEOUT.as_millis()
            ),
        ));
    }
    if timeout_ms == 0 {
        return Err(WasmError::new(
            "invalid_arguments",
            "a module needs a little time to run",
        ));
    }
    let defaults = StageLimits::default();
    let mount_bytes = raw.mount_bytes.unwrap_or(defaults.max_bytes);
    if mount_bytes > defaults.max_bytes {
        return Err(WasmError::new(
            "invalid_arguments",
            format!(
                "a script may lower the run's mount byte limit, not raise it above {} bytes",
                defaults.max_bytes
            ),
        ));
    }
    let mount_files = raw.mount_files.unwrap_or(defaults.max_files);
    if mount_files > defaults.max_files {
        return Err(WasmError::new(
            "invalid_arguments",
            format!(
                "a script may lower the run's mount file limit, not raise it above {}",
                defaults.max_files
            ),
        ));
    }
    Ok((
        memory,
        Duration::from_millis(timeout_ms),
        StageLimits {
            max_bytes: mount_bytes,
            max_files: mount_files,
        },
    ))
}

fn validate_mounts(
    raw: Vec<RawMount>,
    game_reads: Option<&Arc<dyn GameReads>>,
    stored_blobs: Option<&Arc<dyn StoredBlobs>>,
) -> Result<Vec<Mount>, WasmError> {
    let mut mounts = Vec::with_capacity(raw.len());
    for mount in raw {
        let guest = validate_guest(&mount.guest)?;
        let kinds = [
            mount.view.is_some(),
            mount.files.is_some(),
            mount.stored.is_some(),
        ]
        .into_iter()
        .filter(|present| *present)
        .count();
        if kinds != 1 {
            return Err(WasmError::new(
                "invalid_arguments",
                "a mount is a `view`, `files` or `stored`, never more than one",
            ));
        }
        match (mount.view, mount.files) {
            (Some(view), None) => {
                let reads = game_reads.ok_or_else(|| {
                    WasmError::new(
                        "capability_denied",
                        "a view mount needs `game:read` inside a hook bound to an instance",
                    )
                })?;
                if reads.instance().is_none() {
                    return Err(WasmError::new(
                        "capability_denied",
                        "a view mount needs `game:read` inside a hook bound to an instance",
                    ));
                }
                mounts.push(Mount::View {
                    guest,
                    folder: view.folder,
                    patterns: view.patterns,
                });
            }
            (None, Some(files)) => {
                let mut staged = BTreeMap::new();
                for (name, bytes) in files {
                    if !is_safe_relative(&name) {
                        return Err(WasmError::new(
                            "invalid_arguments",
                            format!("`{name}` is not a safe file name inside a mount"),
                        ));
                    }
                    staged.insert(name, bytes.into_bytes());
                }
                mounts.push(Mount::Files {
                    guest,
                    files: staged,
                });
            }
            (None, None) => {
                let keys = mount.stored.unwrap_or_default();
                if keys.is_empty() {
                    return Err(WasmError::new(
                        "invalid_arguments",
                        "a `stored` mount names at least one blob",
                    ));
                }
                if stored_blobs.is_none() {
                    return Err(WasmError::new(
                        "capability_denied",
                        "a stored mount needs a plugin blob store",
                    ));
                }
                for key in &keys {
                    validate_blob_key(key).map_err(|message| {
                        WasmError::new(
                            "invalid_arguments",
                            format!("`{key}` is not a blob name: {message}"),
                        )
                    })?;
                }
                mounts.push(Mount::Stored { guest, keys });
            }
            _ => {
                return Err(WasmError::new(
                    "invalid_arguments",
                    "a mount is a `view`, `files` or `stored`, never more than one",
                ))
            }
        }
    }

    for (index, mount) in mounts.iter().enumerate() {
        for other in mounts.iter().skip(index + 1) {
            let a = mount.guest();
            let b = other.guest();
            if a == b || is_below(a, b) || is_below(b, a) {
                return Err(WasmError::new(
                    "invalid_arguments",
                    format!("guest paths `{a}` and `{b}` overlap; a mount cannot nest or repeat"),
                ));
            }
        }
    }
    Ok(mounts)
}

fn validate_guest(guest: &str) -> Result<String, WasmError> {
    if !guest.starts_with('/') || guest.contains('\\') {
        return Err(WasmError::new(
            "invalid_arguments",
            format!("`{guest}` is not an absolute guest path, like /data"),
        ));
    }
    let parts: Vec<&str> = guest.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() || parts.iter().any(|part| *part == "." || *part == "..") {
        return Err(WasmError::new(
            "invalid_arguments",
            format!("`{guest}` is not a usable guest path"),
        ));
    }
    Ok(format!("/{}", parts.join("/")))
}

fn is_below(parent: &str, child: &str) -> bool {
    child.starts_with(parent) && child.as_bytes().get(parent.len()) == Some(&b'/')
}

fn is_safe_relative(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains('\\')
        && !name.contains(':')
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_paths_are_absolute_and_normalised() {
        assert_eq!(validate_guest("/data/").unwrap(), "/data");
        assert!(validate_guest("data").is_err());
        assert!(validate_guest("/data/../x").is_err());
        assert!(validate_guest("/").is_err());
    }

    #[test]
    fn nested_mounts_are_refused() {
        let raw = vec![
            RawMount {
                guest: "/data".into(),
                view: None,
                files: Some(BTreeMap::from([("a".into(), RawBytes::Text("x".into()))])),
                stored: None,
            },
            RawMount {
                guest: "/data/sub".into(),
                view: None,
                files: Some(BTreeMap::from([("b".into(), RawBytes::Text("y".into()))])),
                stored: None,
            },
        ];
        assert!(validate_mounts(raw, None, None).is_err());
    }

    #[test]
    fn a_file_name_cannot_climb_out_of_a_mount() {
        assert!(!is_safe_relative("../x"));
        assert!(!is_safe_relative("/x"));
        assert!(!is_safe_relative("a//b"));
        assert!(is_safe_relative("a/b.txt"));
    }

    /// A ticker thread that could not be spawned once must not be remembered as
    /// started: that would silently leave every later module without a
    /// deadline, with nothing left to fail on.
    #[test]
    fn a_ticker_that_could_not_start_is_not_recorded_as_started() {
        let started = Mutex::new(false);
        let error = start_ticker_once(&started, || Err(std::io::Error::other("no threads left")))
            .expect_err("a ticker that never started must be reported");
        assert_eq!(error.code, "internal", "{}", error.message);
        assert!(
            !*started.lock().unwrap_or_else(|e| e.into_inner()),
            "a failed spawn must not mark the ticker started"
        );

        // The next module call tries again, and a running ticker is not
        // started a second time.
        let spawns = std::cell::Cell::new(0);
        let spawn = || {
            spawns.set(spawns.get() + 1);
            Ok(())
        };
        start_ticker_once(&started, spawn).expect("the retry starts the ticker");
        start_ticker_once(&started, spawn).expect("an already started ticker is fine");
        assert_eq!(spawns.get(), 1, "the ticker must not be spawned twice");
    }

    /// An engine the runtime refuses is an error for every module call, never a fallback to default
    /// settings: those have no epoch interruption, so a module would run past its deadline.
    #[test]
    fn an_engine_the_runtime_refuses_is_an_error_not_an_unprotected_default() {
        let data = tempfile::tempdir().unwrap();
        let tries = std::cell::Cell::new(0);
        let message = build_engine(data.path(), |_| {
            tries.set(tries.get() + 1);
            Err(wasmtime::Error::msg("refused"))
        })
        .expect_err("no engine may be built");
        assert!(
            message.contains("could not configure the WebAssembly engine"),
            "{message}"
        );
        assert_eq!(
            tries.get(),
            2,
            "with the compile cache, then without it, and nothing else"
        );
    }

    /// A refused compile cache costs only the cache: the retry uses the same hardened settings, and the
    /// engine it builds still interrupts a module at its deadline.
    #[test]
    fn a_refused_cache_retries_the_same_hardened_settings_without_it() {
        let data = tempfile::tempdir().unwrap();
        let tries = std::cell::Cell::new(0);
        let engine = build_engine(data.path(), |config| {
            tries.set(tries.get() + 1);
            if tries.get() == 1 {
                Err(wasmtime::Error::msg("cache refused"))
            } else {
                Engine::new(config)
            }
        })
        .expect("the retry builds the engine");
        assert_eq!(tries.get(), 2);
        // The retry used the hardened settings, not the defaults: a module that needs SIMD (off in
        // the sandbox, on by default) is refused. `(module (func (result v128) v128.const i64x2 0 0))`.
        let mut simd = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        simd.extend_from_slice(&[0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7b]);
        simd.extend_from_slice(&[0x03, 0x02, 0x01, 0x00]);
        simd.extend_from_slice(&[0x0a, 0x16, 0x01, 0x14, 0x00, 0xfd, 0x0c]);
        simd.extend_from_slice(&[0x00; 16]);
        simd.push(0x0b);
        assert!(
            Module::new(&engine, &simd).is_err(),
            "the retried engine accepted a SIMD module, so it was not built with the sandbox's settings"
        );
        // The control: the same bytes are a valid module wherever SIMD is on.
        assert!(Module::new(&Engine::new(&Config::new()).unwrap(), &simd).is_ok());
    }

    /// A stdin that is open and never ready, like a pipe a writer holds.
    struct StallingStdin;

    impl wasmtime_wasi::cli::IsTerminal for StallingStdin {
        fn is_terminal(&self) -> bool {
            false
        }
    }

    impl StdinStream for StallingStdin {
        fn async_stream(&self) -> Box<dyn tokio::io::AsyncRead + Send + Sync> {
            Box::new(StallingReader)
        }
    }

    struct StallingReader;

    impl tokio::io::AsyncRead for StallingReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    #[test]
    fn a_blocked_stdin_read_is_stopped_by_the_time_limit() {
        let data = tempfile::tempdir().expect("temp data root");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("test runtime");
        let started = std::time::Instant::now();
        let limit = Duration::from_millis(200);
        let result = runtime.block_on(execute(
            include_bytes!("../tests/wasm-fixtures/wasm/fs_probe.wasm"),
            "fs_probe.wasm",
            StallingStdin,
            Vec::new(),
            64 * 1024 * 1024,
            limit,
            limit,
            data.path(),
            Arc::new(Semaphore::new(1)),
            false,
        ));
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "a blocked fd_read outlived the deadline: {elapsed:?}"
        );
        let error = result
            .err()
            .unwrap_or_else(|| panic!("the blocked read was not stopped"));
        assert_eq!(error.code, "timeout", "{}", error.message);
    }

    /// These tests measure time while compiling very large modules. Run side
    /// by side on a small machine they starve each other and miss deadlines
    /// that have nothing to do with what they check, so they take turns.
    /// A deadline a cold compile cannot meet, but long enough for the work
    /// before the compile (staging, reading the file) on a busy machine. A run
    /// that times out before it starts compiling never takes a slot at all.
    fn deadline_inside_a_compile(compile_time: Duration) -> Duration {
        (compile_time / 8).max(Duration::from_millis(20))
    }

    fn one_timing_test_at_a_time() -> std::sync::MutexGuard<'static, ()> {
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A valid WASI command module with `functions` small functions, large
    /// enough that a cold compile is much slower than a short deadline.
    /// `variant` makes the bytes unique so the wasmtime compile cache cannot
    /// hide the compile time.
    fn large_module(variant: u64, functions: u32) -> Vec<u8> {
        use wasm_encoder::{
            CodeSection, CustomSection, ExportKind, ExportSection, Function, FunctionSection,
            Instruction, Module as EncodedModule, TypeSection,
        };
        let mut module = EncodedModule::new();
        let mut types = TypeSection::new();
        types.ty().function([], []);
        module.section(&types);
        let mut funcs = FunctionSection::new();
        for _ in 0..functions {
            funcs.function(0);
        }
        module.section(&funcs);
        let mut exports = ExportSection::new();
        exports.export("_start", ExportKind::Func, 0);
        module.section(&exports);
        let mut code = CodeSection::new();
        for _ in 0..functions {
            let mut body = Function::new([]);
            for _ in 0..8 {
                body.instruction(&Instruction::I32Const(1));
                body.instruction(&Instruction::I32Const(2));
                body.instruction(&Instruction::I32Add);
                body.instruction(&Instruction::Drop);
            }
            body.instruction(&Instruction::End);
            code.function(&body);
        }
        module.section(&code);
        module.section(&CustomSection {
            name: "variant".into(),
            data: variant.to_le_bytes().to_vec().into(),
        });
        module.finish()
    }

    /// The deadline covers compilation. When a compile outlasts it, the call
    /// must return at the deadline, not once the abandoned compile finishes.
    ///
    /// The module is deliberately large enough that a cold compile is far
    /// slower than the limit, and the probe uses different bytes so the
    /// wasmtime compile cache cannot hide that. This does not depend on the
    /// machine being slow: the probe measures how long a cold compile takes,
    /// and the assertion is relative to that measurement.
    #[test]
    fn a_compile_that_outlasts_the_deadline_does_not_hold_the_call() {
        let _turn = one_timing_test_at_a_time();
        const FUNCTIONS: u32 = 12_000;

        let data = tempfile::tempdir().expect("temp data root");
        let package = data.path().join("package");
        std::fs::create_dir_all(&package).unwrap();

        // How long a cold compile of this size takes. A different variant for
        // the module below keeps this from warming the cache for it.
        let probe = large_module(1, FUNCTIONS);
        let started = std::time::Instant::now();
        Module::new(&engine(data.path()).expect("the engine"), &probe)
            .expect("the probe module compiles");
        let compile_time = started.elapsed();
        let limit = deadline_inside_a_compile(compile_time);

        let wasm = large_module(2, FUNCTIONS);
        std::fs::write(package.join("big.wasm"), &wasm).unwrap();
        let slots = Arc::new(Semaphore::new(1));
        let started = std::time::Instant::now();
        let outcome = run_inner(
            "big.wasm",
            &package,
            data.path(),
            &format!(
                r#"{{"module":"big.wasm","limits":{{"timeoutMs":{}}}}}"#,
                limit.as_millis()
            ),
            None,
            None,
            slots.clone(),
        );
        let elapsed = started.elapsed();

        let error = outcome.expect_err("the module should hit its deadline");
        assert_eq!(error.code, "timeout", "{}", error.message);
        // If a cold compile is not clearly slower than the limit, the test
        // cannot tell an abandoned compile from a fast one.
        assert!(
            compile_time > Duration::from_millis(200),
            "the probe module compiled in {compile_time:?}, too fast to test the deadline"
        );
        assert!(
            elapsed < compile_time / 2,
            "the call waited {elapsed:?} for a compile that takes {compile_time:?}"
        );
        // Let the abandoned compile finish before the next test takes its turn.
        wait_for_a_free_slot(&slots, compile_time * 3 + Duration::from_secs(5));
    }

    fn echo_package(data: &Path) -> PathBuf {
        let package = data.join("package");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("echo.wasm"),
            include_bytes!("../tests/wasm-fixtures/wasm/echo.wasm"),
        )
        .unwrap();
        package
    }

    fn wait_for_a_free_slot(slots: &Arc<Semaphore>, within: Duration) {
        let deadline = Instant::now() + within;
        while slots.available_permits() == 0 {
            assert!(
                Instant::now() < deadline,
                "the compile slot never came back"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Start a run whose cold compile is far slower than its deadline.
    /// Returns the outcome, how long the call took, and how long a cold compile
    /// of that module takes on this machine.
    fn abandoned_compile(
        data: &Path,
        package: &Path,
        slots: Arc<Semaphore>,
        variant: u64,
    ) -> (Result<WasmRunResult, WasmError>, Duration, Duration) {
        const FUNCTIONS: u32 = 12_000;
        // The engine's first compile pays Cranelift and cache startup, which
        // would make the probe look far slower than the compile it measures.
        Module::new(
            &engine(data).expect("the engine"),
            large_module(variant + 2, 1),
        )
        .expect("the warm-up module compiles");
        let probe = large_module(variant, FUNCTIONS);
        let started = Instant::now();
        Module::new(&engine(data).expect("the engine"), &probe).expect("the probe module compiles");
        let compile_time = started.elapsed();
        let limit = deadline_inside_a_compile(compile_time);

        let wasm = large_module(variant + 1, FUNCTIONS);
        std::fs::write(package.join("big.wasm"), &wasm).unwrap();
        let started = Instant::now();
        let outcome = run_inner(
            "big.wasm",
            package,
            data,
            &format!(
                r#"{{"module":"big.wasm","limits":{{"timeoutMs":{}}}}}"#,
                limit.as_millis()
            ),
            None,
            None,
            slots,
        );
        (outcome, started.elapsed(), compile_time)
    }

    /// A call that cannot get a compile slot waits only until its own deadline,
    /// then says why it never started.
    #[test]
    fn a_call_with_no_free_compile_slot_times_out_at_its_deadline_and_says_why() {
        let _turn = one_timing_test_at_a_time();
        let data = tempfile::tempdir().expect("temp data root");
        let package = echo_package(data.path());
        let slots = Arc::new(Semaphore::new(1));
        let _held = slots.clone().try_acquire_owned().expect("the slot is held");
        let limit = Duration::from_millis(200);

        let started = Instant::now();
        let outcome = run_inner(
            "echo.wasm",
            &package,
            data.path(),
            r#"{"module":"echo.wasm","limits":{"timeoutMs":200}}"#,
            None,
            None,
            slots,
        );
        let elapsed = started.elapsed();

        let error = outcome.expect_err("a call with no free slot should time out");
        assert_eq!(error.code, "timeout", "{}", error.message);
        assert!(
            error.message.to_lowercase().contains("compiling"),
            "the error says why it did not start: {}",
            error.message
        );
        assert_ne!(
            error.message,
            timeout_error(limit).message,
            "the slot wait is not the ordinary timeout message"
        );
        assert!(
            elapsed >= limit * 4 / 5,
            "the call gave up before its deadline: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "the call waited past its deadline: {elapsed:?}"
        );
    }

    #[test]
    fn a_call_waits_for_a_slot_and_runs_when_one_frees_inside_its_deadline() {
        let _turn = one_timing_test_at_a_time();
        let data = tempfile::tempdir().expect("temp data root");
        let package = echo_package(data.path());
        let slots = Arc::new(Semaphore::new(1));
        let held = slots.clone().try_acquire_owned().expect("the slot is held");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });

        let started = Instant::now();
        let outcome = run_inner(
            "echo.wasm",
            &package,
            data.path(),
            r#"{"module":"echo.wasm"}"#,
            None,
            None,
            slots,
        );
        let elapsed = started.elapsed();

        let value = outcome.expect("the call runs once a slot frees");
        assert_eq!(value.exit_code, 0);
        assert!(
            elapsed >= Duration::from_millis(100),
            "the call did not wait for the held slot: {elapsed:?}"
        );
    }

    #[test]
    fn an_abandoned_compile_keeps_its_slot_until_it_finishes() {
        let _turn = one_timing_test_at_a_time();
        let data = tempfile::tempdir().expect("temp data root");
        let package = data.path().join("package");
        std::fs::create_dir_all(&package).unwrap();
        let slots = Arc::new(Semaphore::new(1));

        let (outcome, elapsed, compile_time) =
            abandoned_compile(data.path(), &package, slots.clone(), 21);
        assert!(
            compile_time > Duration::from_millis(200),
            "the probe module compiled in {compile_time:?}, too fast to test the slot"
        );
        assert_eq!(
            outcome.expect_err("the run should hit its deadline").code,
            "timeout"
        );
        assert!(
            elapsed < compile_time / 2,
            "the call waited {elapsed:?} for a compile that takes {compile_time:?}"
        );
        assert_eq!(
            slots.available_permits(),
            0,
            "the abandoned compile gave up its slot before it finished"
        );

        wait_for_a_free_slot(&slots, compile_time * 3 + Duration::from_secs(5));
        assert_eq!(
            slots.available_permits(),
            1,
            "the slot did not come back when the compile finished"
        );
    }

    #[test]
    fn a_slot_is_released_when_the_compile_finishes_even_after_the_call_gave_up() {
        let _turn = one_timing_test_at_a_time();
        let data = tempfile::tempdir().expect("temp data root");
        let package = data.path().join("package");
        std::fs::create_dir_all(&package).unwrap();
        let slots = Arc::new(Semaphore::new(1));

        let (outcome, _, compile_time) =
            abandoned_compile(data.path(), &package, slots.clone(), 31);
        assert_eq!(
            outcome.expect_err("the run should hit its deadline").code,
            "timeout"
        );
        wait_for_a_free_slot(&slots, compile_time * 3 + Duration::from_secs(5));

        std::fs::write(
            package.join("echo.wasm"),
            include_bytes!("../tests/wasm-fixtures/wasm/echo.wasm"),
        )
        .unwrap();
        let later = run_inner(
            "echo.wasm",
            &package,
            data.path(),
            r#"{"module":"echo.wasm"}"#,
            None,
            None,
            slots,
        );
        let value = later.expect("a later call gets the released slot");
        assert_eq!(value.exit_code, 0);
    }

    fn count_files(dir: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if path.is_dir() {
                    count_files(&path)
                } else {
                    1
                }
            })
            .sum()
    }

    #[test]
    fn each_data_root_gets_its_own_engine_and_wasm_cache() {
        let root_a = tempfile::tempdir().expect("first data root");
        let root_b = tempfile::tempdir().expect("second data root");
        let pkg_a = echo_package(root_a.path());
        let pkg_b = root_b.path().join("package");
        std::fs::create_dir_all(&pkg_b).unwrap();
        std::fs::write(
            pkg_b.join("fs_probe.wasm"),
            include_bytes!("../tests/wasm-fixtures/wasm/fs_probe.wasm"),
        )
        .unwrap();
        let slots = Arc::new(Semaphore::new(1));

        let first = run_inner(
            "echo.wasm",
            &pkg_a,
            root_a.path(),
            r#"{"module":"echo.wasm"}"#,
            None,
            None,
            slots.clone(),
        )
        .expect("first data root run");
        assert_eq!(first.exit_code, 0);
        let root_a_cache_files = count_files(&root_a.path().join("wasm-cache"));
        assert!(
            root_a_cache_files > 0,
            "first data root should populate its own wasm-cache"
        );
        assert_eq!(
            count_files(&root_b.path().join("wasm-cache")),
            0,
            "second data root should have no wasm-cache yet"
        );

        let second = run_inner(
            "fs_probe.wasm",
            &pkg_b,
            root_b.path(),
            r#"{"module":"fs_probe.wasm","stdin":"list /"}"#,
            None,
            None,
            slots,
        )
        .expect("second data root run");
        assert_eq!(second.exit_code, 0);
        assert!(
            count_files(&root_b.path().join("wasm-cache")) > 0,
            "second data root should populate its own wasm-cache"
        );
    }

    #[test]
    fn a_refused_runtime_for_one_root_is_not_reused_for_another() {
        let root_a = tempfile::tempdir().expect("first data root");
        let root_b = tempfile::tempdir().expect("second data root");
        let engines = Mutex::new(HashMap::new());

        let tries_a = std::cell::Cell::new(0);
        let err = engine_from(&engines, root_a.path(), |_| {
            tries_a.set(tries_a.get() + 1);
            Err(wasmtime::Error::msg("refused for root A"))
        })
        .expect_err("first root refusal should fail");
        assert_eq!(err.code, "internal");
        assert_eq!(tries_a.get(), 2);

        // The refusal stays recorded for root A instead of retrying or falling back.
        let tries_a_retry = std::cell::Cell::new(0);
        let err_again = engine_from(&engines, root_a.path(), |config| {
            tries_a_retry.set(tries_a_retry.get() + 1);
            Engine::new(config)
        })
        .expect_err("refusal for root A should be remembered");
        assert_eq!(err_again.code, "internal");
        assert_eq!(tries_a_retry.get(), 0);

        // Another data root in the same process is unaffected and gets its own working engine.
        let engine_b = engine_from(&engines, root_b.path(), Engine::new)
            .expect("second data root should not reuse the first root's refusal");
        let _ = Module::new(
            &engine_b,
            include_bytes!("../tests/wasm-fixtures/wasm/echo.wasm"),
        )
        .expect("second root engine compiles modules");
    }
}
