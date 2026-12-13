//! Test seams, carried on the context (MASTER_SPEC §32.9).
//!
//! A seam is state a test installs to reach a window, a fault or a measurement inside production
//! code: a pause between two steps, a journal write made to fail, a volume reading stood in for.
//! Production never installs one, so an unset seam costs one cheap check.
//!
//! **A seam belongs to the context it was installed on.** Clones of a context share their seams, so
//! an operation that hands a clone to another thread still reaches its hook, on any thread. Two
//! contexts never share one. A seam in a process-wide `static` let one test's hook catch another
//! test's code, because plain `cargo test` runs a binary's tests as threads in one process; a seam
//! in a `thread_local!` could not reach code the operation ran on another thread. Both failed only
//! on the platform whose CI did not run one process per test.
//!
//! Every test that installs a seam asserts the seam fired: a pause that never triggers must fail
//! the test rather than pass it silently.

use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub use crate::game_tool_swap::{RunHook, VolumeSeam, WriteFaultHook};

/// The hook that makes a deployment folder's rename fail, standing in for a file the game or
/// a tool holds open, which Windows will not rename a folder over.
pub type RenameFaultHook = std::sync::Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// The test seams of one context. Clone it to share them: an operation that carries a clone of its
/// context onto another thread carries the same seams.
#[derive(Clone, Default)]
pub struct TestSeams(Arc<Seams>);

/// The seam slots. Every slot is empty in production; a seam is read under a short lock (or an
/// atomic for the counters), which is far below the cost of the I/O each one sits beside.
///
/// Each installed hook also has an adjacent atomic saying it is installed, so the check a
/// production operation makes on every pass is one atomic load and no lock.
#[derive(Default)]
struct Seams {
    settings_cache: Mutex<Option<SettingsCacheHook>>,
    settings_cache_hook_installed: AtomicBool,
    db_open: Mutex<Option<DbOpenHook>>,
    db_open_installed: AtomicBool,
    db_open_hits: AtomicUsize,
    settings_refresh_period: Mutex<Option<Duration>>,
    settings_refresh_period_hits: AtomicUsize,
    volume: Mutex<Option<VolumeSeam>>,
    volume_installed: AtomicBool,
    volume_hits: AtomicUsize,
    volume_free_space: Mutex<Option<VolumeFreeSpaceHook>>,
    proton_prefix: Mutex<Option<PathBuf>>,
    proton_prefix_hits: AtomicUsize,
    run_hook: Mutex<Option<RunHook>>,
    run_hook_installed: AtomicBool,
    run_hook_hits: AtomicUsize,
    write_fault: Mutex<Option<WriteFaultHook>>,
    write_fault_installed: AtomicBool,
    write_fault_hits: AtomicUsize,
    plan_calls: AtomicUsize,
    rename_fault: Mutex<Option<RenameFaultHook>>,
    rename_fault_installed: AtomicBool,
    rename_fault_hits: AtomicUsize,
    #[cfg(debug_assertions)]
    path_denial: Mutex<Option<(PathBuf, Arc<AtomicUsize>)>>,
    update_fault: Mutex<Option<usize>>,
    update_fault_armed: AtomicBool,
    update_stops: AtomicUsize,
    #[cfg(debug_assertions)]
    base_build_pauses: Mutex<Vec<Arc<BaseBuildPause>>>,
    #[cfg(debug_assertions)]
    create_pin_pause: PauseSlot,
    #[cfg(debug_assertions)]
    /// Between a create's build and the base lock it holds to publish its pin: the window where a
    /// removal can finish in between, leaving a record with no folder behind.
    create_lock_pause: PauseSlot,
    #[cfg(debug_assertions)]
    restore_rename_pause: PauseSlot,
    /// Between a restore writing the instance manifest and anything looking at it again: the
    /// moment a crash or a scan used to see the snapshot's base on the disk while the row named
    /// another.
    #[cfg(debug_assertions)]
    restore_manifest_pause: PauseSlot,
    /// Where a plugin install should stop, so a test sees the files and the journal exactly as a
    /// killed process leaves them.
    #[cfg(debug_assertions)]
    install_crash: Mutex<Option<crate::plugins::install::InstallCrashPoint>>,
    #[cfg(debug_assertions)]
    install_hook: Mutex<Option<InstallHook>>,
    /// The process table a liveness question is answered from, so every source of "could not tell"
    /// can be made to happen in a test (MASTER_SPEC §32.13).
    process_view: Mutex<Option<Arc<dyn crate::process_identity::ProcessView>>>,
    process_view_installed: AtomicBool,
    process_view_hits: AtomicUsize,
    /// The grace period an object collection gives a newly written object.
    object_grace: Mutex<Option<std::time::Duration>>,
    /// Between a manual catalog install reading and checking the player's chosen file and the
    /// content store reading the archive: the window in which a download manager, a browser or a
    /// sync tool replaces the file.
    #[cfg(debug_assertions)]
    catalog_file_checked: Mutex<Option<CatalogFileCheckedHook>>,
    #[cfg(debug_assertions)]
    catalog_file_checked_hits: AtomicUsize,
    /// Ubuntu's AppArmor restriction on unprivileged user namespaces, when a test stands in for it.
    apparmor_userns_restriction: Mutex<Option<bool>>,
    apparmor_userns_restriction_hits: AtomicUsize,
    object_collection_after_live: Mutex<Option<ObjectCollectionHook>>,
    /// Between a user-files catch-up's check of a session and the lock its restore takes: the
    /// window where another restore can finish that session and another one start.
    user_files_recovery_checked: Mutex<Option<ObjectCollectionHook>>,
    pack_migration_interruption: Mutex<Option<PackMigrationInterruption>>,
    pack_migration_interruptions: AtomicUsize,
    #[cfg(test)]
    snapshot_migration_stop_after_place: Mutex<Option<usize>>,
    #[cfg(test)]
    snapshot_migration_stops: AtomicUsize,
    #[cfg(test)]
    snapshot_migration_before_unlink: Mutex<Option<SnapshotMigrationUnlinkHook>>,
    #[cfg(debug_assertions)]
    save_backup_before_copy: Mutex<Option<ObjectCollectionHook>>,
}

impl TestSeams {
    /// Make [`probe_path`](Self::probe_path) report "could not tell" for one path, so every
    /// reader that must not turn an error into "nothing there" (MASTER_SPEC §32.13) can be tested
    /// against a permission denial or a sharing violation. The returned counter says whether the
    /// production code asked about that path at all.
    #[cfg(debug_assertions)]
    pub fn deny_path_probe(&self, path: PathBuf) -> Arc<AtomicUsize> {
        let hits = Arc::new(AtomicUsize::new(0));
        *slot(&self.0.path_denial) = Some((path, hits.clone()));
        hits
    }

    /// What the operating system says is at `path`, without an error becoming "nothing there".
    pub(crate) fn probe_path(&self, path: &Path) -> agora_game_api::probe::Probe {
        #[cfg(debug_assertions)]
        if let Some((denied, hits)) = slot(&self.0.path_denial).as_ref() {
            if crate::game_user_files::paths_eq_exact(path, denied) {
                hits.fetch_add(1, Ordering::Relaxed);
                return agora_game_api::probe::Probe::CantTell(
                    std::io::ErrorKind::PermissionDenied.into(),
                );
            }
        }
        agora_game_api::probe::probe(path)
    }
}

/// Simulate an error or process loss after migration commits and before the pack merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackMigrationInterruption {
    FailMerge,
    Crash,
}

impl TestSeams {
    pub fn set_pack_migration_interruption(&self, interruption: PackMigrationInterruption) {
        *slot(&self.0.pack_migration_interruption) = Some(interruption);
    }

    pub fn take_pack_migration_interruption(&self) -> Option<PackMigrationInterruption> {
        let interruption = slot(&self.0.pack_migration_interruption).take();
        if interruption.is_some() {
            self.0
                .pack_migration_interruptions
                .fetch_add(1, Ordering::Relaxed);
        }
        interruption
    }

    pub fn pack_migration_interruptions(&self) -> usize {
        self.0.pack_migration_interruptions.load(Ordering::Relaxed)
    }
}

type ObjectCollectionHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(debug_assertions)]
type CatalogFileCheckedHook = Arc<dyn Fn(&Path) + Send + Sync>;

#[cfg(debug_assertions)]
impl TestSeams {
    /// Stand in for the moment after a manual catalog install has read and checked the player's
    /// chosen file, before anything imports it: a test replaces or rewrites the file there.
    pub fn set_catalog_file_checked(&self, hook: CatalogFileCheckedHook) {
        *slot(&self.0.catalog_file_checked) = Some(hook);
    }

    /// How many times the hook above was reached.
    pub fn catalog_file_checked_hits(&self) -> usize {
        self.0.catalog_file_checked_hits.load(Ordering::Relaxed)
    }
}

impl TestSeams {
    /// Say the player's chosen file has been read and checked, before the import reads anything.
    pub(crate) fn catalog_file_checked(&self, file: &Path) {
        #[cfg(debug_assertions)]
        {
            let hook = slot(&self.0.catalog_file_checked).clone();
            if let Some(hook) = hook {
                self.0
                    .catalog_file_checked_hits
                    .fetch_add(1, Ordering::Relaxed);
                hook(file);
            }
        }
        #[cfg(not(debug_assertions))]
        let _ = file;
    }
}

#[cfg(test)]
type SnapshotMigrationUnlinkHook = Arc<dyn Fn(&Path) + Send + Sync>;

#[cfg(test)]
impl TestSeams {
    pub(crate) fn set_snapshot_migration_before_unlink(&self, hook: SnapshotMigrationUnlinkHook) {
        *slot(&self.0.snapshot_migration_before_unlink) = Some(hook);
    }

    pub(crate) fn snapshot_migration_before_unlink(&self, path: &Path) {
        let hook = slot(&self.0.snapshot_migration_before_unlink).clone();
        if let Some(hook) = hook {
            hook(path);
        }
    }

    pub fn set_snapshot_migration_stop_after_place(&self, after: Option<usize>) {
        *slot(&self.0.snapshot_migration_stop_after_place) = after;
    }

    pub(crate) fn snapshot_migration_should_stop(&self, placed: usize) -> bool {
        let stop = *slot(&self.0.snapshot_migration_stop_after_place) == Some(placed);
        if stop {
            self.0
                .snapshot_migration_stops
                .fetch_add(1, Ordering::Relaxed);
        }
        stop
    }

    pub(crate) fn snapshot_migration_stops(&self) -> usize {
        self.0.snapshot_migration_stops.load(Ordering::Relaxed)
    }
}

/// Observable database work during a settings gate check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsCacheEvent {
    OpenConnection,
    ReadVersion,
    BeforeValuesRead,
    ReadValues,
}

type SettingsCacheHook = Arc<dyn Fn(SettingsCacheEvent) -> rusqlite::Result<()> + Send + Sync>;

/// Test hook that opens the local state database in place of
/// `db::local_state_connection` / `db::local_state_connection_read_only`.
pub type DbOpenHook = Arc<dyn Fn(&Path) -> anyhow::Result<rusqlite::Connection> + Send + Sync>;

impl TestSeams {
    /// Observe cache I/O and pause after the version SELECT, before reading values.
    /// A fault at `ReadVersion` or `ReadValues` stands in for an error from that read.
    pub fn set_settings_cache_hook(&self, hook: SettingsCacheHook) {
        *slot(&self.0.settings_cache) = Some(hook);
        self.0
            .settings_cache_hook_installed
            .store(true, Ordering::Release);
    }

    pub(crate) fn settings_cache_event(&self, event: SettingsCacheEvent) -> rusqlite::Result<()> {
        if !self.0.settings_cache_hook_installed.load(Ordering::Acquire) {
            return Ok(());
        }
        let hook = slot(&self.0.settings_cache).clone();
        match hook {
            Some(hook) => hook(event),
            None => Ok(()),
        }
    }

    /// Override the backstop period. Use the context's clock to advance it.
    pub fn set_settings_refresh_period(&self, period: Duration) {
        *slot(&self.0.settings_refresh_period) = Some(period);
    }

    #[allow(dead_code)] // Read when the cache is implemented.
    pub(crate) fn settings_refresh_period_override(&self) -> Option<Duration> {
        let period = *slot(&self.0.settings_refresh_period);
        if period.is_some() {
            self.0
                .settings_refresh_period_hits
                .fetch_add(1, Ordering::Relaxed);
        }
        period
    }

    /// Count how often a refresh used the test's period override.
    pub fn settings_refresh_period_hits(&self) -> usize {
        self.0.settings_refresh_period_hits.load(Ordering::Relaxed)
    }

    /// Install a hook that opens the local state database in place of
    /// `db::local_state_connection` / `db::local_state_connection_read_only`, or clear it.
    pub fn set_db_open_hook(&self, hook: Option<DbOpenHook>) {
        let installed = hook.is_some();
        *slot(&self.0.db_open) = hook;
        self.0.db_open_installed.store(installed, Ordering::Release);
    }

    /// Clear the local state database open hook.
    pub fn clear_db_open_hook(&self) {
        self.set_db_open_hook(None);
    }

    /// Consult an installed database-open hook for `path`. Returns `None` in production (one
    /// atomic load) and `Some(result)` when a test installed a hook, counting one hit.
    pub(crate) fn open_db(&self, path: &Path) -> Option<anyhow::Result<rusqlite::Connection>> {
        if !self.0.db_open_installed.load(Ordering::Acquire) {
            return None;
        }
        let hook = slot(&self.0.db_open).clone()?;
        self.0.db_open_hits.fetch_add(1, Ordering::Relaxed);
        Some(hook(path))
    }

    /// How many times an installed database-open hook was called with this context.
    pub fn db_open_hits(&self) -> usize {
        self.0.db_open_hits.load(Ordering::Relaxed)
    }
}

#[cfg(debug_assertions)]
type InstallHook = Arc<dyn Fn(crate::plugins::install::InstallCrashPoint) + Send + Sync>;
type VolumeFreeSpaceHook = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// Lock a slot, taking the value back from a panic that left it poisoned: a seam is test state, and
/// a test that panicked must not poison every later seam of the same operation.
fn slot<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(|error| error.into_inner())
}

// ---------------------------------------------------------------------------
// Volume
// ---------------------------------------------------------------------------

impl TestSeams {
    /// Observe a plugin operation boundary while the writer still holds its lock.
    #[cfg(debug_assertions)]
    pub fn set_install_hook(&self, hook: Option<InstallHook>) {
        *slot(&self.0.install_hook) = hook;
    }

    /// Stand in for the volume check and the free space of this context's operations, or clear it.
    pub fn set_volume_seam(&self, seam: Option<VolumeSeam>) {
        *slot(&self.0.volume) = seam;
        self.0
            .volume_installed
            .store(seam.is_some(), Ordering::Release);
    }

    /// The volume stand-in of this context, empty in production.
    ///
    /// One atomic load when no stand-in is installed; the lock is taken only when a test installed
    /// one, which also counts the hit. A test asserts that count went up: an installation the code
    /// never consulted is a dead seam, not a passing test.
    pub(crate) fn volume_seam(&self) -> VolumeSeam {
        if !self.0.volume_installed.load(Ordering::Acquire) {
            return VolumeSeam::default();
        }
        let seam = slot(&self.0.volume).unwrap_or_default();
        self.0.volume_hits.fetch_add(1, Ordering::Relaxed);
        seam
    }

    /// How many times an installed volume stand-in was read with this context.
    pub fn volume_hits(&self) -> usize {
        self.0.volume_hits.load(Ordering::Relaxed)
    }

    /// Stand in for the free space of individual destinations.
    pub fn set_volume_free_space(&self, hook: VolumeFreeSpaceHook) {
        *slot(&self.0.volume_free_space) = Some(hook);
    }

    pub(crate) fn volume_free_space(&self, path: &Path) -> Option<u64> {
        let hook = slot(&self.0.volume_free_space).clone()?;
        hook(path)
    }

    /// Give Steam instances a temporary Proton prefix independent of platform and discovery.
    pub fn set_proton_prefix(&self, prefix: PathBuf) {
        *slot(&self.0.proton_prefix) = Some(prefix);
    }

    pub(crate) fn proton_prefix(&self) -> Option<PathBuf> {
        let prefix = slot(&self.0.proton_prefix).clone()?;
        self.0.proton_prefix_hits.fetch_add(1, Ordering::Relaxed);
        Some(prefix)
    }

    pub fn proton_prefix_hits(&self) -> usize {
        self.0.proton_prefix_hits.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Process table
// ---------------------------------------------------------------------------

impl TestSeams {
    /// Stand in for the process table this context's liveness questions are answered from, or
    /// clear it.
    ///
    /// The seam exists because every "could not tell" the process check can return needs a source
    /// a test can make happen: a failed lookup of the recorded pid, a table that lists nothing, a
    /// job query that fails (MASTER_SPEC §32.13).
    pub fn set_process_view(&self, view: Option<Arc<dyn crate::process_identity::ProcessView>>) {
        let installed = view.is_some();
        *slot(&self.0.process_view) = view;
        self.0
            .process_view_installed
            .store(installed, Ordering::Release);
    }

    /// The process table stand-in of this context, empty in production.
    ///
    /// One atomic load when none is installed; the lock is taken only when a test installed one,
    /// which also counts the hit. A test asserts that count went up: a seam the code never
    /// consulted is a dead seam, not a passing test.
    pub(crate) fn process_view(&self) -> Option<Arc<dyn crate::process_identity::ProcessView>> {
        if !self.0.process_view_installed.load(Ordering::Acquire) {
            return None;
        }
        let view = slot(&self.0.process_view).clone();
        if view.is_some() {
            self.0.process_view_hits.fetch_add(1, Ordering::Relaxed);
        }
        view
    }

    /// How many times an installed process-table stand-in was read with this context.
    pub fn process_view_hits(&self) -> usize {
        self.0.process_view_hits.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Ubuntu's AppArmor restriction on unprivileged user namespaces
// ---------------------------------------------------------------------------

impl TestSeams {
    /// Stand in for `/proc/sys/kernel/apparmor_restrict_unprivileged_userns`, or clear it to read
    /// the file.
    ///
    /// The seam exists because the answer decides what the player is told when the Linux view
    /// cannot create its user namespace, and only some hosts (Ubuntu 24.04 and later) restrict it:
    /// a test must be able to say "this host restricts it" on a machine that does not.
    pub fn set_apparmor_userns_restriction(&self, restricted: Option<bool>) {
        *slot(&self.0.apparmor_userns_restriction) = restricted;
    }

    /// What this context says the restriction is, `None` to read the kernel's own file. The lock is
    /// taken only when a test installed one, which also counts the hit.
    pub(crate) fn apparmor_userns_restriction(&self) -> Option<bool> {
        let installed = *slot(&self.0.apparmor_userns_restriction);
        if installed.is_some() {
            self.0
                .apparmor_userns_restriction_hits
                .fetch_add(1, Ordering::Relaxed);
        }
        installed
    }

    /// How many times an installed answer was read with this context.
    pub fn apparmor_userns_restriction_hits(&self) -> usize {
        self.0
            .apparmor_userns_restriction_hits
            .load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Object collection grace
// ---------------------------------------------------------------------------

impl TestSeams {
    /// Set the grace period an object collection gives a newly written object, or clear it to the
    /// hour production uses (MASTER_SPEC §32.8).
    ///
    /// A test that wants to see what a collection frees passes zero: a fixture writes its objects
    /// milliseconds before the collection runs, so the real hour would keep every one of them.
    pub fn set_object_grace(&self, grace: Option<std::time::Duration>) {
        *slot(&self.0.object_grace) = grace;
    }

    /// The grace period this context's collections use, `None` for the production hour.
    pub(crate) fn object_grace(&self) -> Option<std::time::Duration> {
        *slot(&self.0.object_grace)
    }

    /// Run a test's hook after collection lists live instances and before it lists other owners.
    pub fn set_object_collection_after_live(&self, hook: Option<ObjectCollectionHook>) {
        *slot(&self.0.object_collection_after_live) = hook;
    }

    /// Install the hook that runs after a user-files catch-up checked a session and before its
    /// restore takes the lock, or clear it.
    pub fn set_user_files_recovery_checked(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *slot(&self.0.user_files_recovery_checked) = hook;
    }

    pub(crate) fn user_files_recovery_checked(&self) {
        let hook = slot(&self.0.user_files_recovery_checked).clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn object_collection_after_live(&self) -> Option<ObjectCollectionHook> {
        slot(&self.0.object_collection_after_live).clone()
    }
}

// ---------------------------------------------------------------------------
// Tool swap hooks
// ---------------------------------------------------------------------------

impl TestSeams {
    /// Install the hook that fires at the swap's windows, or clear it.
    pub fn set_run_hook(&self, hook: Option<RunHook>) {
        let installed = hook.is_some();
        *slot(&self.0.run_hook) = hook;
        self.0
            .run_hook_installed
            .store(installed, Ordering::Release);
    }

    /// Clear the run hook.
    pub fn clear_run_hook(&self) {
        self.set_run_hook(None);
    }

    /// Install the hook that makes chosen journal writes fail, or clear it.
    pub fn set_write_fault_hook(&self, hook: Option<WriteFaultHook>) {
        let installed = hook.is_some();
        *slot(&self.0.write_fault) = hook;
        self.0
            .write_fault_installed
            .store(installed, Ordering::Release);
    }

    /// Clear the journal write-fault hook.
    pub fn clear_write_fault_hook(&self) {
        self.set_write_fault_hook(None);
    }

    /// The run hook of this context, cloned out so a hook may install or clear one. One atomic load
    /// when none is installed, and every time the hook is handed out counts one hit.
    pub(crate) fn run_hook(&self) -> Option<RunHook> {
        if !self.0.run_hook_installed.load(Ordering::Acquire) {
            return None;
        }
        let hook = slot(&self.0.run_hook).clone();
        if hook.is_some() {
            self.0.run_hook_hits.fetch_add(1, Ordering::Relaxed);
        }
        hook
    }

    /// How many times an installed run hook fired with this context.
    pub fn run_hook_hits(&self) -> usize {
        self.0.run_hook_hits.load(Ordering::Relaxed)
    }

    /// Whether a journal write to `path` fails right now. `false` unless this context's test
    /// installed a fault hook that names the path. One atomic load when none is installed; a write
    /// the hook fails counts one hit.
    pub fn write_fault_fires(&self, path: &Path) -> bool {
        if !self.0.write_fault_installed.load(Ordering::Acquire) {
            return false;
        }
        let hook = slot(&self.0.write_fault).clone();
        let fires = hook.is_some_and(|hook| hook(path));
        if fires {
            self.0.write_fault_hits.fetch_add(1, Ordering::Relaxed);
        }
        fires
    }

    /// How many journal writes an installed fault hook made fail with this context.
    pub fn write_fault_hits(&self) -> usize {
        self.0.write_fault_hits.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Deploy
// ---------------------------------------------------------------------------

impl TestSeams {
    /// Count one run of the deployment planner.
    pub(crate) fn note_plan_call(&self) {
        self.0.plan_calls.fetch_add(1, Ordering::Relaxed);
    }

    /// How many times the planner has run with this context. The product never reads it; the
    /// benchmark and the launch tests count the plans one operation makes.
    pub fn plan_calls(&self) -> usize {
        self.0.plan_calls.load(Ordering::Relaxed)
    }

    /// Install the hook that makes a deployment folder's rename fail, or clear it.
    pub fn set_rename_fault_hook(&self, hook: Option<RenameFaultHook>) {
        let installed = hook.is_some();
        *slot(&self.0.rename_fault) = hook;
        self.0
            .rename_fault_installed
            .store(installed, Ordering::Release);
    }

    /// Clear the deployment rename-fault hook.
    pub fn clear_rename_fault_hook(&self) {
        self.set_rename_fault_hook(None);
    }

    /// Whether renaming `folder` fails right now. `false` unless this context's test installed a
    /// fault hook that names it. One atomic load when none is installed; a rename the hook fails
    /// counts one hit.
    pub fn rename_fault_fires(&self, folder: &Path) -> bool {
        if !self.0.rename_fault_installed.load(Ordering::Acquire) {
            return false;
        }
        let hook = slot(&self.0.rename_fault).clone();
        let fires = hook.is_some_and(|hook| hook(folder));
        if fires {
            self.0.rename_fault_hits.fetch_add(1, Ordering::Relaxed);
        }
        fires
    }

    /// How many deployment renames an installed fault hook made fail with this context.
    pub fn rename_fault_hits(&self) -> usize {
        self.0.rename_fault_hits.load(Ordering::Relaxed)
    }

    /// The test seam for crash safety: the next in-place update with this context stops once it
    /// has made `changes` changes to the farm and leaves its marker behind, as a process stop
    /// would. `None` turns the seam off.
    pub fn set_update_fault_after(&self, changes: Option<usize>) {
        *slot(&self.0.update_fault) = changes;
        self.0
            .update_fault_armed
            .store(changes.is_some(), Ordering::Release);
    }

    /// Take the armed stop for one in-place update.
    ///
    /// The update that claims it is the only one the stop can reach: a second update run on a
    /// clone of the same context gets `None`, so one update's stops can never be spent by another
    /// (two instances updated at once share the context, not the stop).
    pub(crate) fn claim_update_fault(&self) -> Option<usize> {
        if !self.0.update_fault_armed.load(Ordering::Acquire) {
            return None;
        }
        let claimed = slot(&self.0.update_fault).take();
        if claimed.is_none() {
            self.0.update_fault_armed.store(false, Ordering::Release);
        }
        claimed
    }

    /// Count one stop the armed fault made.
    pub(crate) fn note_update_stop(&self) {
        self.0.update_stops.fetch_add(1, Ordering::Relaxed);
    }

    /// How many in-place updates the armed fault stopped with this context.
    pub fn update_stops(&self) -> usize {
        self.0.update_stops.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Debug-only pauses
// ---------------------------------------------------------------------------

/// Where a base build's test pause fires.
#[cfg(debug_assertions)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BaseBuildPauseKind {
    /// Right after the folder is renamed into place.
    AfterRename,
    /// After the early pinning check of a damaged record, before its locked re-check.
    BeforePinRecheck,
}

#[cfg(debug_assertions)]
struct BaseBuildPause {
    kind: BaseBuildPauseKind,
    root: PathBuf,
    reached: AtomicBool,
}

/// A registered base-build pause. `reached` says the build arrived at its window and is waiting;
/// `release` stops asking and lets it go.
#[cfg(debug_assertions)]
pub struct BaseBuildPauseHandle {
    seams: TestSeams,
    pause: Arc<BaseBuildPause>,
}

#[cfg(debug_assertions)]
impl BaseBuildPauseHandle {
    /// Whether the registered build has reached its pause and is waiting.
    pub fn reached(&self) -> bool {
        self.pause.reached.load(Ordering::SeqCst)
    }

    /// Stop asking; the parked build, if any, continues from its pause.
    pub fn release(&self) {
        let mut pauses = slot(&self.seams.0.base_build_pauses);
        pauses.retain(|pause| !Arc::ptr_eq(pause, &self.pause));
    }
}

/// A pause armed on one name (a base id, an instance id) that a later step waits at and an
/// explicit call releases.
///
/// Keyed by name so a registration left behind by a finished test never parks an unrelated
/// operation in the same context.
#[cfg(debug_assertions)]
#[derive(Default)]
struct PauseSlot {
    target: Mutex<Option<String>>,
    reached: AtomicBool,
}

#[cfg(debug_assertions)]
impl PauseSlot {
    fn set(&self, target: Option<&str>) {
        *slot(&self.target) = target.map(str::to_string);
        self.reached.store(false, Ordering::SeqCst);
    }

    fn reached(&self) -> bool {
        self.reached.load(Ordering::SeqCst)
    }

    fn wait_if_target(&self, name: &str) {
        if !self.is_target(name) {
            return;
        }
        // Reached stays true for this arming: a test whose operation never arrived must assert it
        // and fail loudly.
        self.reached.store(true, Ordering::SeqCst);
        while self.is_target(name) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        self.reached.store(false, Ordering::SeqCst);
    }

    fn is_target(&self, name: &str) -> bool {
        slot(&self.target).as_deref() == Some(name)
    }
}

#[cfg(debug_assertions)]
impl TestSeams {
    /// Test seam: make the next plugin install stop (panic) at `point`, the way a killed process
    /// leaves an install. `None` disarms it.
    ///
    /// A test asserts the seam fired: an install that never reached the point must fail the test,
    /// not pass silently.
    pub fn set_install_crash(&self, point: Option<crate::plugins::install::InstallCrashPoint>) {
        *slot(&self.0.install_crash) = point;
    }

    /// Stop the install here if this context asked it to.
    pub(crate) fn install_crash_point(&self, point: crate::plugins::install::InstallCrashPoint) {
        let hook = slot(&self.0.install_hook).clone();
        if let Some(hook) = hook {
            hook(point);
        }
        if *slot(&self.0.install_crash) == Some(point) {
            panic!("a test cut this plugin install short at {point:?}");
        }
    }

    /// Test seam: make the next base build under `base_root` stop right after it renames its
    /// folder into place, until the returned handle is released.
    pub fn pause_base_build_after_rename(&self, base_root: &Path) -> BaseBuildPauseHandle {
        self.register_base_build_pause(BaseBuildPauseKind::AfterRename, base_root)
    }

    /// Test seam: make the next base build under `base_root` stop after its early pinning check of
    /// a damaged record and before its locked re-check, until the returned handle is released.
    pub fn pause_base_build_before_pin_recheck(&self, base_root: &Path) -> BaseBuildPauseHandle {
        self.register_base_build_pause(BaseBuildPauseKind::BeforePinRecheck, base_root)
    }

    fn register_base_build_pause(
        &self,
        kind: BaseBuildPauseKind,
        base_root: &Path,
    ) -> BaseBuildPauseHandle {
        let pause = Arc::new(BaseBuildPause {
            kind,
            root: base_root.to_path_buf(),
            reached: AtomicBool::new(false),
        });
        slot(&self.0.base_build_pauses).push(pause.clone());
        BaseBuildPauseHandle {
            seams: self.clone(),
            pause,
        }
    }

    /// Stop the build here if this context registered a pause of `kind` under `base_root`.
    pub(crate) fn base_build_pause_point(&self, kind: BaseBuildPauseKind, base_root: &Path) {
        let pause = slot(&self.0.base_build_pauses)
            .iter()
            .find(|pause| pause.kind == kind && pause.root == base_root)
            .cloned();
        let Some(pause) = pause else {
            return;
        };
        // Reached stays true for this registration: a test whose build never arrived must assert
        // it and fail loudly.
        pause.reached.store(true, Ordering::SeqCst);
        loop {
            let still_asked = slot(&self.0.base_build_pauses)
                .iter()
                .any(|registered| Arc::ptr_eq(registered, &pause));
            if !still_asked {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Test seam: make the next instance whose pin names `base_id` stop after taking the base's
    /// lock and before publishing that pin, until this is called with `None`. A create and an
    /// imported instance's registration both publish a pin this way.
    pub fn set_create_pause_before_publishing_pin(&self, base_id: Option<&str>) {
        self.0.create_pin_pause.set(base_id);
    }

    /// Whether a paused pin publisher has reached the window and is waiting.
    pub fn create_pause_before_publishing_pin_reached(&self) -> bool {
        self.0.create_pin_pause.reached()
    }

    /// Stop the pin publisher here if this context asked it to.
    pub(crate) fn create_pin_pause_point(&self, base_id: &str) {
        self.0.create_pin_pause.wait_if_target(base_id);
    }

    /// Test seam: make the next create that pins `base_id` stop between building the base and
    /// taking the base's lock for its pin, until this is called with `None`. That is the window a
    /// removal can finish in and leave a record with no folder behind.
    pub fn set_create_pause_before_locking_base(&self, base_id: Option<&str>) {
        self.0.create_lock_pause.set(base_id);
    }

    /// Whether a paused create has reached the window and is waiting.
    pub fn create_pause_before_locking_base_reached(&self) -> bool {
        self.0.create_lock_pause.reached()
    }

    /// Stop the create here if this context asked it to.
    pub(crate) fn create_lock_pause_point(&self, base_id: &str) {
        self.0.create_lock_pause.wait_if_target(base_id);
    }

    /// Test seam: make the next restore of `instance_id` pause right after its rename, until this
    /// is called with `None`.
    pub fn set_restore_pause_after_rename_for(&self, instance_id: Option<&str>) {
        self.0.restore_rename_pause.set(instance_id);
    }

    /// Whether a paused restore has reached its rename and is waiting.
    pub fn restore_pause_after_rename_reached(&self) -> bool {
        self.0.restore_rename_pause.reached()
    }

    /// Stop the restore here if this context asked it to.
    pub(crate) fn restore_rename_pause_point(&self, instance_id: &str) {
        self.0.restore_rename_pause.wait_if_target(instance_id);
    }

    /// Test seam: make the next restore of `instance_id` pause once the restored manifest is on
    /// the disk, until this is called with `None`.
    pub fn set_restore_pause_after_manifest_for(&self, instance_id: Option<&str>) {
        self.0.restore_manifest_pause.set(instance_id);
    }

    /// Whether a paused restore has written its manifest and is waiting.
    pub fn restore_pause_after_manifest_reached(&self) -> bool {
        self.0.restore_manifest_pause.reached()
    }

    /// Stop the restore here if this context asked it to.
    pub(crate) fn restore_manifest_pause_point(&self, instance_id: &str) {
        self.0.restore_manifest_pause.wait_if_target(instance_id);
    }

    #[cfg(debug_assertions)]
    pub fn set_save_backup_before_copy(&self, hook: Option<ObjectCollectionHook>) {
        *slot(&self.0.save_backup_before_copy) = hook;
    }

    #[cfg(debug_assertions)]
    pub(crate) fn save_backup_before_copy(&self) {
        let hook = slot(&self.0.save_backup_before_copy).clone();
        if let Some(hook) = hook {
            hook();
        }
    }
}
