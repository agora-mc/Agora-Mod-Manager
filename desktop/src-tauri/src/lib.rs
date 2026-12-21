pub mod app_settings;
pub mod auth;
pub mod commands;
pub mod crash_export;
pub mod crash_investigation;
pub mod dependency_ops;
pub mod downloads;
pub mod games;
pub use agora_core::{download, error, models};
pub use agora_game_minecraft::loader_manifests;

pub mod governance;
pub mod instance_lockfile;
pub mod instances;
pub mod java_runtime;
pub mod launcher_profiles;
pub mod loader_commands;
pub mod loadouts;
pub mod mc_launch;
pub mod mc_skins;
pub mod mc_worlds;
pub mod mod_bisect;
pub mod mod_install;
pub mod mod_updates;
pub mod modrinth_raw;
pub mod mojang;
pub mod pack_merge;
pub mod providers;
pub use agora_game_minecraft::override_sanitizer;
pub mod mcp;
pub mod parity;
pub mod paths;
pub mod plugins;
pub mod registry;
pub mod registry_sync;
pub mod snapshots;
pub use agora_game_minecraft::state;
pub mod technic;
pub mod user_files_watcher;
pub mod version_cache;

use state::LauncherState;
use tauri::Manager;

/// Shared type alias for the managed core context.
type ManagedCoreContext = std::sync::Arc<std::sync::Mutex<agora_core::ctx::CoreContext>>;

/// The games this build supports. A refused compiled package is a build bug,
/// not user input. Skyrim is not compiled in: it arrives through the installed
/// official plugin.
fn build_game_registry() -> agora_core::game_registry::GameRegistryBuilder {
    let mut builder = agora_core::game_registry::GameRegistry::builder();
    agora_game_minecraft::register_into(&mut builder)
        .expect("build bug: the Minecraft package was refused");
    builder
}

/// Return a clone of the initialized core context for adapter commands.
pub fn core_context<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> agora_core::error::LauncherResult<agora_core::ctx::Ctx> {
    if let Some(state) = app.try_state::<ManagedCoreContext>() {
        return state
            .lock()
            .map(|ctx| plugins::with_events(app, ctx.clone()))
            .map_err(|_| agora_core::error::LauncherError::Generic {
                code: "ERR_CORE_CONTEXT_LOCK".into(),
                message: "Core context is unavailable.".into(),
            });
    }
    let paths = crate::paths::app_paths(app).map_err(|error| {
        agora_core::error::LauncherError::Generic {
            code: "ERR_APP_PATHS".into(),
            message: error.to_string(),
        }
    })?;
    let games = build_game_registry();
    agora_core::ctx::CoreContext::initialize(paths, games).map(|(ctx, _)| {
        plugins::with_events(app, ctx.with_user_files_watcher(user_files_watcher::start))
    })
}

/// Pull the instance id out of a `--launch <id>` / `--launch=<id>` argv.
///
/// Sanitized here rather than trusted: argv reaches this from a desktop
/// shortcut or a shell, so it is external input even though it looks internal.
/// An id that does not survive sanitizing is not a real instance and is
/// dropped rather than passed on.
fn launch_arg(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let candidate = if let Some(rest) = arg.strip_prefix("--launch=") {
            rest.to_string()
        } else if arg == "--launch" {
            iter.next()?.to_string()
        } else {
            continue;
        };
        let sanitized = agora_core::paths::sanitize_id(&candidate);
        if !sanitized.is_empty() && sanitized == candidate {
            return Some(sanitized);
        }
        return None;
    }
    None
}

/// A `--launch <id>` seen in this process's own argv at startup.
///
/// The single-instance path can emit an event because the frontend is already
/// listening. A cold start cannot: `setup` runs before any listener is
/// attached, so an event there goes nowhere. The id is parked here instead and
/// the frontend collects it once, on mount.
#[derive(Default)]
pub struct PendingCliLaunch(pub std::sync::Mutex<Option<String>>);

/// Run the Tauri application.
/// Tell the UI when another Agora program (usually the CLI, driven by an AI
/// agent) changes an instance, so it reloads instead of showing stale state.
///
/// Polling a handful of small files once a second costs next to nothing and
/// works the same on every platform, which a filesystem watcher does not.
fn watch_external_changes(app: tauri::AppHandle, locks_root: std::path::PathBuf) {
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
    let spawned = std::thread::Builder::new()
        .name("external-changes".into())
        .spawn(move || {
            use tauri::Emitter;
            let mut feed = agora_core::change_feed::ChangeFeed::new(&locks_root);
            loop {
                std::thread::sleep(POLL_INTERVAL);
                let changes = feed.poll();
                if !changes.is_empty() {
                    let _ = app.emit("instances-changed-externally", changes);
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("[core] external change watcher unavailable: {error}");
    }
}

/// Initialize core, asking before the two overrides the local database safety
/// net requires: starting fresh over a database from a newer Agora, and
/// migrating without a pre-migration backup.
fn initialize_core_with_choices(
    paths: agora_core::app_paths::AppPaths,
) -> agora_core::error::LauncherResult<(
    agora_core::ctx::CoreContext,
    Vec<String>,
    agora_core::db::LocalStateStartupReport,
)> {
    let mut options = agora_core::db::LocalStateOpenOptions::default();
    loop {
        match agora_core::ctx::CoreContext::initialize_with_local_state_options(
            paths.clone(),
            build_game_registry(),
            agora_core::plugins::official::RegistryTrust::production(),
            &options,
        ) {
            Ok((ctx, warnings, report)) => {
                return Ok((
                    ctx.with_user_files_watcher(user_files_watcher::start),
                    warnings,
                    report,
                ));
            }
            Err(error) => {
                let code = error.code();
                if code == agora_core::db::ERR_LOCAL_STATE_NEWER {
                    let accepted = rfd::MessageDialog::new()
                        .set_level(rfd::MessageLevel::Warning)
                        .set_title("Agora's database is from a newer version")
                        .set_description(format!(
                            "{error}\n\nStart with a fresh database? The newer file is kept, \
                             never deleted."
                        ))
                        .set_buttons(rfd::MessageButtons::YesNo)
                        .show();
                    if !matches!(accepted, rfd::MessageDialogResult::Yes) {
                        return Err(error);
                    }
                    options.accept_newer_schema = true;
                } else if code == agora_core::db::ERR_LOCAL_STATE_BACKUP_FAILED {
                    let accepted = rfd::MessageDialog::new()
                        .set_level(rfd::MessageLevel::Warning)
                        .set_title("Agora could not back up its database")
                        .set_description(format!(
                            "{error}\n\nMigrate without a backup? The database may not be \
                             recoverable if the migration fails."
                        ))
                        .set_buttons(rfd::MessageButtons::YesNo)
                        .show();
                    if !matches!(accepted, rfd::MessageDialogResult::Yes) {
                        return Err(error);
                    }
                    options.accept_missing_backup = true;
                } else {
                    return Err(error);
                }
            }
        }
    }
}

/// Tell the player, once, what startup did to the local database.
fn show_startup_notices(report: &agora_core::db::LocalStateStartupReport) {
    if let Some(recovery) = &report.recovered_corrupt {
        let description = match &recovery.restored_from {
            Some(backup) => format!(
                "Agora found the local database damaged and restored the newest good backup.\n\n\
                 The damaged file was kept at:\n{}\n\nThe backup restored was:\n{}",
                recovery.kept_at.display(),
                backup.display()
            ),
            None => format!(
                "Agora found the local database damaged and no good backup was available, so it \
                 started with a fresh database.\n\nThe damaged file was kept at:\n{}",
                recovery.kept_at.display()
            ),
        };
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Agora recovered the local database")
            .set_description(description)
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
    }
    if let Some(newer) = &report.newer_schema_kept {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Agora started with a fresh database")
            .set_description(format!(
                "The local database (schema version {}) was written by a newer Agora. It was \
                 kept at:\n{}",
                newer.found,
                newer.kept_at.display()
            ))
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
    }
}

/// The text of the startup recovery notice: every action and warning on its own line, or `None`
/// when the pass found nothing to do or report.
fn recovery_notice_text(
    report: &agora_core::startup_recovery::StartupRecoveryReport,
) -> Option<String> {
    if report.is_empty() {
        return None;
    }
    let mut lines: Vec<&str> = report.actions.iter().map(String::as_str).collect();
    lines.extend(report.warnings.iter().map(String::as_str));
    Some(lines.join("\n"))
}

/// Tell the player, once, what startup recovery did or could not do — the same way the local
/// database notices above are shown. A recovery that needs a hand is surfaced here, not only
/// logged.
fn show_recovery_notice(report: &agora_core::startup_recovery::StartupRecoveryReport) {
    let Some(text) = recovery_notice_text(report) else {
        return;
    };
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title("Agora recovered interrupted work at startup")
        .set_description(text)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// What the player reads when startup cannot continue.
///
/// The whole chain, not its outermost line: a refused migration reports what it refused — the
/// row, the id, both names — in the step that failed, and the outer messages only say that the
/// step failed. A release build has no console, and the `setup` callback returning an error closes
/// the window that was about to open, so this dialog is the only thing the player sees.
fn fatal_startup_message(error: &dyn std::fmt::Display) -> String {
    format!(
        "Agora could not start because its local data could not be opened.\n\n{error:#}\n\n\
         The message above names what needs attention; the log file has the rest."
    )
}

/// Show a startup failure the player can read. Blocking: startup is over either way.
fn show_fatal_startup_error(message: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Agora could not start")
        .set_description(message)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

pub fn run() {
    agora_core::lock_manager::set_program_name("Agora app");
    if let Some(success) = user_files_watcher::run_if_requested() {
        if !success {
            std::process::exit(1);
        }
        return;
    }
    // Minecraft is a game package; register it with core before any context
    // is built (idempotent, so the helper below may repeat it).
    // Log startup so the user can verify from the log file that they are
    // actually running the freshly-compiled binary (not a stale one). When
    // diagnosing OAuth issues, the absence of this line means the running
    // app predates the latest cargo build.
    crate::auth::log_line(&format!(
        "AGORA BIN STARTED build_nonce={}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    ));
    // Read this process's own argv before Tauri takes over. A shortcut clicked
    // while Agora is closed lands here; one clicked while it is running lands
    // in the single-instance callback below.
    let pending_cli_launch = PendingCliLaunch(std::sync::Mutex::new(launch_arg(
        &std::env::args().collect::<Vec<_>>(),
    )));

    let mut context = tauri::generate_context!();
    // Keep WebView cookies and localStorage (including appearance) with a
    // portable copy instead of sharing the installed application's profile.
    if cfg!(target_os = "windows") && commands::is_portable_mode() {
        for window in &mut context.config_mut().app.windows {
            window.create = false;
        }
    }

    tauri::Builder::default()
        .manage(LauncherState::default())
        .manage(mcp::McpServerManager::default())
        .manage(plugins::ManagedPlugins::default())
        .manage(downloads::DownloadsWatcher::default())
        .manage(games::catalog::ManualDownloads::default())
        .manage(pack_merge::PackReviews::default())
        .manage(pending_cli_launch)
        .plugin(tauri_plugin_shell::init())
        // Deliberately no `tauri_plugin_sql` or `tauri_plugin_store`. Every
        // query in this app runs in agora-core through rusqlite, and settings
        // persist through core's own state files, so neither plugin ever had a
        // caller: no frontend import, no Rust use, and no capability granting
        // their permissions. Registering them anyway only added an unreachable
        // SQL and filesystem surface to the app.
        // Update checks are signature-verified against the `pubkey` in
        // tauri.conf.json; an unsigned or wrongly-signed bundle is rejected by
        // the plugin before anything is installed.
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Deliberately no `tauri_plugin_cli`. It requires a `plugins.cli`
        // block in tauri.conf.json and panics at startup without one, and
        // nothing here reads its parse results: `launch_arg` reads argv
        // directly, which is all a single `--launch <id>` flag needs. A
        // registered plugin whose output is never consumed is a second source
        // of truth for the argument list and a startup failure waiting to
        // happen.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // A second launch focuses the existing window instead of starting
            // a duplicate process (which previously could leave orphaned
            // windows such as the Microsoft sign-in webview behind).
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_focus();
            }
            // ...and if it carried `--launch <id>`, hand that to the running
            // app. This is what makes a desktop shortcut work: the shortcut
            // starts a second process, single-instance forwards its argv here,
            // and the already-running window does the launching.
            if let Some(instance_id) = launch_arg(&args) {
                use tauri::Emitter;
                let _ = app.emit("cli-launch", instance_id);
            }
        }))
        .invoke_handler(tauri::generate_handler![
            plugins::plugins_emergency_stop,
            plugins::set_plugins_emergency_stop,
            plugins::set_plugin_scripts_allowed,
            plugins::start_plugins,
            plugins::list_plugins,
            plugins::list_plugin_contributions,
            plugins::preview_plugin_package,
            plugins::preview_plugin_folder,
            plugins::install_plugin_package,
            plugins::plugin_check_update,
            plugins::plugin_apply_update,
            plugins::list_official_plugins,
            plugins::install_official_plugin,
            plugins::update_official_plugin,
            plugins::rollback_official_plugin,
            plugins::plugin_surfaces,
            plugins::plugin_set_surface,
            plugins::restore_plugin_data,
            plugins::add_plugin_development_folder,
            plugins::set_plugin_enabled,
            plugins::uninstall_plugin,
            plugins::disable_all_plugins,
            plugins::render_plugin_view,
            plugins::run_plugin_command,
            plugins::run_plugin_diagnostic,
            plugins::apply_plugin_repair,
            plugins::run_plugin_launch_checks,
            plugins::plugin_instance_opened,
            plugins::get_plugin_settings,
            plugins::set_plugin_setting,
            plugins::read_plugin_log,
            commands::take_pending_cli_launch,
            registry::commands::browse_items,
            registry::commands::fetch_community_image,
            registry::commands::for_you_items,
            registry::commands::get_registry_item,
            registry::commands::list_categories,
            registry::commands::list_pack_mods,
            registry::commands::list_pack_versions,
            registry::commands::plan_curated_pack,
            registry_sync::check_registry_update,
            registry_sync::get_registry_status,
            registry_sync::get_connectivity_status,
            mod_install::commands::extract_overrides,
            instances::commands::list_instances,
            instances::commands::get_instance_detail,
            instances::commands::create_instance,
            instances::commands::delete_instance,
            instances::commands::list_recently_deleted,
            instances::commands::restore_deleted_instance,
            instances::commands::purge_deleted_instance,
            instances::commands::unlock_instance,
            instances::commands::lock_instance,
            instances::commands::rename_instance,
            instances::commands::revert_instance,
            mc_launch::launch_instance,
            mc_launch::launch_instance_direct,
            mc_launch::launch_instance_with_recovery,
            mc_launch::query_launch_state,
            mod_install::commands::resolve_install_plan,
            mod_install::commands::apply_install_plan,
            mod_install::commands::cancel_install,
            mod_updates::check_instance_updates,
            mod_updates::get_cached_instance_updates,
            mod_updates::get_cached_all_updates,
            mod_updates::get_update_changelogs,
            mod_updates::set_mod_update_pinned,
            mod_updates::clear_cached_instance_updates,
            snapshots::get_lkg_marker,
            instance_lockfile::export_lockfile,
            instance_lockfile::save_lockfile_export,
            instance_lockfile::import_lockfile,
            snapshots::detect_drift,
            instance_lockfile::verify_lockfile,
            instance_lockfile::repair_lockfile,
            snapshots::list_snapshots,
            snapshots::create_snapshot,
            snapshots::restore_snapshot,
            snapshots::delete_snapshot,
            instances::commands::list_capturable_template_files,
            instances::commands::list_instance_templates,
            java_runtime::scan_runtime_prune,
            instances::commands::get_migration_report,
            mc_launch::get_launch_history,
            instances::commands::set_instance_wrapper_command,
            instances::commands::set_instance_window_size,
            instances::commands::set_instance_launch_hooks,
            instances::commands::set_instance_notes,
            instances::commands::set_instance_sharing,
            instances::commands::list_instance_groups,
            instances::commands::set_instance_group,
            instances::commands::create_desktop_shortcut,
            mc_worlds::get_shared_screenshot_status,
            mc_worlds::link_shared_screenshots,
            mc_worlds::unlink_shared_screenshots,
            mod_updates::preview_pack_update,
            mod_updates::apply_pack_update,
            pack_merge::pack_list,
            pack_merge::pack_plan,
            pack_merge::pack_replan,
            pack_merge::pack_apply,
            pack_merge::pack_discard,
            instances::commands::plan_version_migration,
            instances::commands::run_version_migration,
            mod_bisect::get_bisect_session,
            mod_bisect::start_bisect,
            mod_bisect::apply_bisect_trial,
            mod_bisect::record_bisect_outcome,
            mod_bisect::step_back_bisect,
            mod_bisect::cancel_bisect,
            snapshots::export_backup,
            snapshots::game_backup_bytes,
            snapshots::import_backup,
            snapshots::preview_backup_import,
            snapshots::apply_backup_retention,
            mod_install::commands::get_mod_groups,
            mod_install::commands::set_mod_group,
            mod_install::commands::rename_mod_group,
            mod_install::commands::delete_mod_group,
            java_runtime::run_runtime_prune,
            instances::commands::create_instance_template,
            instances::commands::update_instance_template,
            instances::commands::delete_instance_template,
            instances::commands::apply_instance_template,
            loadouts::list_loadout_profiles,
            loadouts::create_loadout_profile,
            loadouts::list_loadout_unlisted_mods,
            loadouts::preview_loadout_update,
            loadouts::update_loadout_profile,
            loadouts::apply_loadout_profile,
            loadouts::delete_loadout_profile,
            mod_install::commands::import_instance,
            mod_install::commands::preview_import_name,
            mod_install::commands::preview_pack_instance_name,
            mod_install::commands::cancel_operation,
            mod_install::commands::detect_launchers,
            instances::commands::clone_instance_cmd,
            instances::commands::check_instance_health,
            instances::commands::check_all_instance_health,
            loader_commands::list_loader_versions,
            loader_commands::plan_loader_change,
            loader_commands::change_loader_version,
            loader_commands::list_manifest_loaders,
            loader_commands::list_manifest_mc_versions,
            loader_commands::list_snapshot_versions,
            crash_export::export_crash_report,
            app_settings::get_setting,
            downloads::downloads_list,
            downloads::downloads_scan,
            downloads::downloads_ignore,
            downloads::downloads_add,
            downloads::downloads_default_folder,
            app_settings::set_setting,
            app_settings::evaluate_controlify_offer,
            app_settings::decline_controlify_offer,
            app_settings::reset_controlify_offer,
            commands::focus_main_window,
            auth::github_login,
            auth::github_login_poll,
            auth::github_logout,
            auth::get_auth_status,
            auth::get_github_profile,
            games::crash_answers::get_crash_answer,
            games::crash_answers::list_crash_answers,
            games::crash_answers::analyze_crash_text,
            games::crash_answers::analyze_crash_file,
            games::crash_answers::read_crash_artifact,
            games::crash_answers::reveal_crash_artifact,
            crash_investigation::investigate_instance_evidence,
            version_cache::list_mod_versions,
            version_cache::list_mod_versions_load_more,
            mod_install::commands::check_mod_compat,
            mod_install::commands::batch_check_compat,
            commands::pick_open_file,
            commands::pick_open_files,
            instances::commands::set_custom_instance_icon,
            instances::commands::set_custom_mod_icon,
            instances::commands::get_custom_icon,
            commands::pick_directory,
            mod_install::commands::discover_launcher_imports,
            mod_install::commands::plan_launcher_imports,
            mod_install::commands::execute_launcher_imports,
            mod_install::commands::export_instance_pack,
            mod_install::commands::export_sourceless_mods,
            mod_install::commands::import_instance_pack,
            mod_install::commands::plan_pack_import,
            mod_install::commands::discard_pack_review,
            mod_install::commands::retry_pack_import_entries,
            modrinth_raw::commands::is_modrinth_enabled,
            modrinth_raw::commands::search_modrinth,
            modrinth_raw::commands::list_modrinth_categories,
            modrinth_raw::commands::list_modrinth_loaders,
            modrinth_raw::commands::list_modrinth_game_versions,
            modrinth_raw::commands::list_raw_modrinth_versions,
            modrinth_raw::commands::fetch_modrinth_project,
            technic::technic_search,
            technic::technic_pack_detail,
            technic::install_technic_solder_pack,
            technic::install_technic_zip_pack,
            registry::commands::list_mod_reviews,
            governance::commands::get_governance_config,
            governance::commands::get_governance_summary,
            parity::local_state_report,
            parity::registry_under_review,
            parity::registry_audit_log,
            parity::registry_resolutions,
            governance::commands::get_item_vote,
            governance::commands::set_item_vote,
            governance::commands::list_governance_events,
            governance::commands::run_governance_diagnostics,
            mod_install::commands::list_instance_content,
            mod_install::commands::enrich_instance_content,
            mod_install::commands::get_content_sharing,
            mod_install::commands::preview_content_sharing_conversion,
            mod_install::commands::set_content_sharing,
            crash_investigation::investigate_crash,
            crash_investigation::resolve_crash_suspect_file,
            crash_investigation::disable_mod_for_test,
            crash_investigation::enable_mod_for_test,
            mod_install::commands::disable_instance_mod,
            mod_install::commands::enable_instance_mod,
            mod_install::commands::minecraft_add_stored_content,
            mod_install::commands::set_datapack_worlds,
            mod_install::commands::sync_instance_datapacks,
            mod_install::commands::list_instance_worlds,
            mc_worlds::list_worlds,
            mc_worlds::rename_world,
            mc_worlds::copy_world,
            mc_worlds::delete_world,
            mc_worlds::export_world,
            mc_worlds::import_world,
            mc_worlds::list_servers,
            mc_worlds::list_screenshots,
            mc_worlds::list_recent_play,
            mc_worlds::read_screenshot,
            mc_worlds::rename_screenshot,
            mc_worlds::delete_screenshot,
            mc_worlds::add_server,
            mc_worlds::update_server,
            mc_worlds::remove_server,
            mc_worlds::move_server,
            mc_worlds::ping_server,
            mc_skins::skin_profile,
            mc_skins::skin_library,
            mc_skins::add_skin_to_library,
            mc_skins::remove_skin_from_library,
            mc_skins::wear_saved_skin,
            mc_skins::reset_skin,
            mc_skins::set_cape,
            app_settings::get_proxy_setting,
            app_settings::set_proxy_setting,
            crash_export::list_shareable_logs,
            crash_export::preview_log_share,
            crash_export::share_log,
            crash_investigation::confirm_crash_fix,
            crash_investigation::report_still_crashing,
            dependency_ops::get_dependency_graph,
            dependency_ops::get_orphaned_dependencies,
            dependency_ops::explain_mod_presence,
            dependency_ops::get_disable_plan,
            dependency_ops::get_removal_plan,
            dependency_ops::get_install_plan,
            dependency_ops::enable_mod_with_auto_deps,
            mcp::start_mcp_server,
            mcp::stop_mcp_server,
            mcp::get_mcp_status,
            mcp::get_mcp_token,
            mcp::regenerate_mcp_token,
            mcp::get_mcp_skill_content,
            commands::bundled_cli_path,
            mcp::set_mcp_approval,
            auth::msa_begin_login,
            auth::msa_open_verification_url,
            auth::msa_complete_login,
            auth::msa_cancel_login,
            auth::msa_get_status,
            auth::msa_account_store_status,
            auth::msa_repair_accounts,
            auth::credential_storage_status,
            auth::msa_refresh,
            auth::msa_logout,
            auth::msa_list_accounts,
            auth::msa_switch_account,
            auth::msa_remove_account,
            java_runtime::compute_gc_args,
            providers::browse_search,
            providers::browse_load_more,
            providers::browse_page,
            providers::list_content_providers,
            providers::list_provider_categories,
            providers::set_content_provider_enabled,
            providers::provider_project,
            providers::provider_versions,
            providers::provider_install_preview,
            providers::provider_install_pack,
            providers::install_catalog_provider_pack,
            mod_install::commands::export_server_environment,
            mc_launch::kill_process,
            mod_install::commands::import_modrinth_pack_by_url,
            registry::commands::get_curated_annotation,
            app_settings::get_windows_accent_color,
            mojang::detect_mojang_launcher,
            mojang::test_launcher_path,
            loader_commands::repair_instance_loader,
            java_runtime::list_java_runtimes,
            java_runtime::ensure_java_runtime,
            java_runtime::remove_unused_java_runtimes,
            java_runtime::inspect_java_executable,
            java_runtime::update_instance_java,
            java_runtime::update_instance_jvm,
            java_runtime::recommend_instance_memory,
            instances::commands::instance_recovery_status,
            instances::commands::instance_recovery_resolve,
            java_runtime::cancel_java_runtime,
            commands::open_instance_folder,
            commands::open_data_folder,
            commands::is_portable_mode,
            commands::reveal_path,
            commands::restart_app,
            commands::open_external_url,
            games::discovery::games_list,
            games::icons::games_icon,
            games::instance_icons::games_instance_set_icon,
            games::instance_icons::games_instance_icon,
            games::discovery::games_discover,
            games::discovery::games_add_folder,
            games::discovery::games_remove_folder,
            games::discovery::games_steam_status,
            games::discovery::games_steam_connect,
            games::discovery::games_steam_disconnect,
            games::bases::games_base_list,
            games::bases::games_base_build,
            games::bases::games_base_verify,
            games::bases::games_base_remove,
            games::bases::games_base_repair_framework,
            games::instances::games_instance_list,
            games::instances::games_instance_get,
            games::instances::games_instance_create,
            games::instances::games_instance_delete,
            games::instances::games_instance_rename,
            games::instances::games_instance_clone,
            games::instances::games_instance_stop,
            games::instances::games_instance_deleted_list,
            games::instances::games_instance_restore_deleted,
            games::instances::games_instance_purge_deleted,
            games::instances::games_instance_check,
            games::instances::games_instance_set_deployment,
            games::instances::games_instance_launch,
            games::instances::games_instance_steam_status,
            games::linux_launch::games_instance_last_wrap,
            games::content::games_content_list,
            games::content::games_content_add,
            games::content::games_content_verify,
            games::content::games_content_remove,
            games::content::games_instance_content_list,
            games::content::games_instance_content_add,
            games::content::games_instance_content_remove,
            games::content::games_instance_content_set_enabled,
            games::content::games_instance_content_move,
            games::library::games_library_list,
            games::library::games_library_fill_details,
            games::library::games_library_unused,
            games::library::games_library_instances,
            games::library::games_library_icon,
            games::library::games_library_cache_icon,
            games::fomod::games_fomod_show,
            games::fomod::games_fomod_install,
            games::plugins::games_plugins_lists,
            games::plugins::games_plugins_list,
            games::plugins::games_plugins_sorter_notes,
            games::plugins::games_plugins_set_active,
            games::plugins::games_plugins_set_locked,
            games::plugins::games_plugins_move,
            games::plugins::games_plugins_sort,
            games::plugins::games_plugins_update_masterlist,
            games::plugins::games_plugins_check,
            games::plugins::games_plugins_conflicts,
            games::plugins::games_plugins_rules,
            games::plugins::games_plugins_rule_add,
            games::plugins::games_plugins_rule_remove,
            games::plugins::games_plugins_conflict_action,
            games::ini_saves::games_ini_get,
            games::ini_saves::games_ini_set,
            games::ini_saves::games_mod_inis_list,
            games::ini_saves::games_mod_ini_get,
            games::ini_saves::games_mod_ini_set,
            games::ini_saves::games_mod_ini_reset,
            games::ini_saves::games_mod_ini_keep_game_version,
            games::ini_saves::games_mod_ini_restore_mine,
            games::ini_saves::games_saves_get,
            games::ini_saves::games_saves_set,
            games::ini_saves::games_saves_backup,
            games::ini_saves::games_saves_backup_for_session,
            games::ini_saves::games_saves_backups,
            games::ini_saves::games_saves_restore,
            games::tools::games_tools_list,
            games::tools::games_tools_save_inputs,
            games::tools::games_tools_run,
            games::tools::games_tools_rollback,
            games::tools::games_tools_remove,
            games::tools::games_tools_diff,
            games::tools::games_tools_swap_costs,
            games::tools::games_tools_swap_status,
            games::parity::games_instance_is_default,
            games::parity::games_instance_set_default,
            games::parity::games_instance_deploy,
            games::parity::games_instance_undeploy,
            games::parity::games_instance_content_set_own_copy,
            games::parity::games_tools_swap_remove_copy,
            games::tools::games_tools_swap_restore,
            games::tools::games_user_tools_list,
            games::tools::games_user_tools_add,
            games::tools::games_user_tools_remove,
            games::tools::games_user_tools_find,
            games::tools::games_user_tools_run,
            games::tools::games_user_tools_outputs,
            games::tools::games_user_tools_use_output,
            games::tools::games_tools_outputs,
            games::tools::games_tools_use_output,
            games::import::games_import_mo2_scan,
            games::import::games_import_mo2,
            games::import::games_import_vortex_scan,
            games::import::games_import_vortex_multi,
            games::import::games_import_vortex_suggest,
            games::import::games_import_mo2_suggest,
            games::import::games_import_mo2_multi,
            games::import::games_import_vortex,
            games::catalog::games_catalog_list,
            games::catalog::games_catalog_install,
            games::catalog::games_catalog_manual_download_lookup,
            games::user_files::games_user_files_status,
            games::user_files::games_user_files_restore,
            games::support::games_support_list,
            games::support::games_support_set_enabled,
        ])
        .setup(|app| {
            #[cfg(target_os = "windows")]
            if commands::is_portable_mode() {
                let webview_data = agora_core::app_paths::AppPaths::platform_default()
                    .root()
                    .join("webview");
                let webview_data = std::path::absolute(webview_data)?;
                std::fs::create_dir_all(&webview_data)?;
                for window in &app.config().app.windows {
                    tauri::WebviewWindowBuilder::from_config(app, window)?
                        .data_directory(webview_data.clone())
                        .build()?;
                }
            }
            #[cfg(target_os = "windows")]
            commands::focus_after_restart(app.handle());
            if let Err(error) = crate::paths::migrate_legacy_data_dir(app.handle()) {
                eprintln!("Failed to migrate legacy Agora data directory: {error}");
            }
            // Initialize CoreContext from the shared core-owned data directory.
            // Keep one clone for startup maintenance after the managed state is
            // installed; maintenance is optional and must never delay setup.
            let startup_maintenance_ctx = match crate::paths::app_paths(app.handle()) {
                Ok(paths) => match initialize_core_with_choices(paths) {
                    Ok((ctx, warnings, report)) => {
                        for w in &warnings {
                            eprintln!("[core] {w}");
                        }
                        show_startup_notices(&report);
                        // One startup recovery pass over every crash journal, the same one the
                        // CLI and the MCP listener run (MASTER_SPEC §32.11). A journal that
                        // belongs to a live operation in another process is left alone and
                        // reported, never recovered underneath it.
                        let recovery_report = agora_core::startup_recovery::run_at_startup(&ctx);
                        for line in recovery_report.actions.iter().chain(&recovery_report.warnings)
                        {
                            eprintln!("[core] {line}");
                        }
                        show_recovery_notice(&recovery_report);
                        let maintenance_ctx = ctx.clone();
                        watch_external_changes(
                            app.handle().clone(),
                            ctx.lock_manager.locks_root().to_path_buf(),
                        );
                        let downloads_ctx = ctx.clone();
                        app.manage(ManagedCoreContext::new(std::sync::Mutex::new(ctx)));
                        let watcher = app
                            .state::<downloads::DownloadsWatcher>()
                            .inner()
                            .clone();
                        downloads::watch_downloads(
                            app.handle().clone(),
                            downloads_ctx,
                            watcher,
                        );
                        Some(maintenance_ctx)
                    }
                    Err(e) => {
                        let message = fatal_startup_message(&e);
                        eprintln!("{message}");
                        show_fatal_startup_error(&message);
                        return Err(Box::new(e));
                    }
                },
                Err(e) => {
                    let message = fatal_startup_message(&format!("Failed to resolve app data dir: {e}"));
                    eprintln!("{message}");
                    show_fatal_startup_error(&message);
                    return Err(format!("Failed to resolve app data dir: {e}").into());
                }
            };

            let handle = app.handle().clone();
            tauri::async_runtime::block_on(async move {
                // Dev-only: seed registry.db from a local compiler build when
                // running `tauri:dev`. The re-seed path copies an unverified
                // local db+sig pair (acceptable in debug builds, which relax
                // signature checks) â€” must NEVER run in release binaries, where
                // it could overwrite the CI-signed registry from any
                // registry.db found in the cwd parent walk.
                #[cfg(debug_assertions)]
                if let Err(e) = crate::registry_sync::seed_from_local_build(&handle) {
                    eprintln!("Failed to seed registry: {}", e);
                }
                if let Some(ctx) = startup_maintenance_ctx {
                    // Prewarm remains bounded and launch never depends on it (maintenance.rs:1).
                    let prewarm_ctx = ctx.clone();
                    tauri::async_runtime::spawn(async move {
                        match agora_game_minecraft::maintenance::prewarm_recent_instances(prewarm_ctx).await {
                            Ok(summary) if summary.warmed > 0 => eprintln!(
                                "[core] warmed {} recent instance cache(s) ({} skipped, {} failed)",
                                summary.warmed, summary.skipped, summary.failed
                            ),
                            Ok(_) => {}
                            Err(error) => {
                                eprintln!("[core] startup cache warmup unavailable: {error}")
                            }
                        }
                    });
                    // Recently deleted: entries past the player's window (the
                    // setting every game shares) or over the size budget go to
                    // the OS trash; failures leave them in place.
                    let cleanup_ctx = ctx.clone();
                    tauri::async_runtime::spawn(async move {
                        let days = agora_core::game_instance::trash::retention_days(&cleanup_ctx);
                        match agora_game_minecraft::maintenance::cleanup_recently_deleted(
                            cleanup_ctx,
                            crate::instances::trash_adapter(),
                            days,
                        )
                        .await
                        {
                            Ok(summary) if summary.purged > 0 || summary.failed > 0 => eprintln!(
                                "[core] recently deleted: {} purged, {} could not be purged (left in place)",
                                summary.purged, summary.failed
                            ),
                            Ok(_) => {}
                            Err(error) => {
                                eprintln!("[core] recently deleted cleanup unavailable: {error}")
                            }
                        }
                    });
                    // Bounded background sweep for update caches: refreshes ALL
                    // instances without blocking cold start (task_scheduler /
                    // BlockingPriority::Background). Silent offline via
                    // NetworkPolicy (network.rs), never errors.
                    let sweep_ctx = ctx.clone();
                    tauri::async_runtime::spawn(async move {
                        match agora_game_minecraft::update_cache::sweep_all_updates(sweep_ctx).await {
                            Ok(summary) if summary.updated > 0 => eprintln!(
                                "[core] update sweep refreshed {} instance(s) ({} skipped, {} failed, offline={})",
                                summary.updated, summary.skipped, summary.failed, summary.offline_skipped
                            ),
                            Ok(summary) if summary.offline_skipped => {
                                eprintln!("[core] update sweep skipped (offline/lockdown)");
                            }
                            Ok(_) => {}
                            Err(error) => {
                                eprintln!("[core] update sweep unavailable: {error}")
                            }
                        }
                    });
                }
                // Start MCP server if enabled.
                if let Some(core_state) = handle.try_state::<ManagedCoreContext>() {
                    match core_state.lock() {
                        Ok(ctx) => {
                            let svc = agora_core::settings::SettingsService::new(ctx.clone());
                            match svc.get_bool("ai_mcp_enabled") {
                                Ok(true) => {
                                    let mcp_app = handle.clone();
                                    tauri::async_runtime::spawn(async move {
                                        let manager =
                                            mcp_app.state::<crate::mcp::McpServerManager>();
                                        if let Err(e) = manager.start(mcp_app.clone()).await {
                                            eprintln!("Failed to start MCP server: {e}",);
                                        }
                                    });
                                }
                                Ok(false) => {}
                                Err(e) => {
                                    eprintln!("Failed to read MCP setting: {e}");
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("Core context lock failed for MCP startup: {e}");
                        }
                    }
                } else {
                    eprintln!("Core context not available, skipping MCP auto-start");
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                if let Some(manager) = window.try_state::<crate::mcp::McpServerManager>() {
                    manager.request_shutdown();
                }
                // Closing the main window must also close a pending Microsoft
                // sign-in webview; otherwise the app stays alive with an
                // orphaned login window and a relaunch starts a second process.
                if window.label() == "main" {
                    if let Some(msa_window) = window.get_webview_window("msa-login") {
                        let _ = msa_window.destroy();
                    }
                }
            }
        })
        .run(context)
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use agora_game_api::GameId;

    /// Skyrim ships as an official plugin, so a build that registers it at
    /// startup would be the old compiled package sneaking back in.
    #[test]
    fn the_shipped_registry_does_not_compile_in_skyrim() {
        let registry = super::build_game_registry().build();
        assert!(registry.game(&GameId::minecraft()).is_some());
        assert!(
            registry.game(&GameId::new("skyrim-se").unwrap()).is_none(),
            "Skyrim must come from the official plugin, not the compiled registry"
        );
    }

    /// The desktop surfaces startup recovery to the player exactly when the pass did something or
    /// could not do something: an empty report shows no dialog.
    #[test]
    fn a_recovery_notice_is_shown_only_when_there_is_something_to_say() {
        use agora_core::startup_recovery::StartupRecoveryReport;
        assert_eq!(
            super::recovery_notice_text(&StartupRecoveryReport::default()),
            None
        );
        let report = StartupRecoveryReport {
            actions: vec!["Put back the real Data folder of skyrim-se.".to_string()],
            warnings: vec!["A tool swap was not put back: needs a hand.".to_string()],
        };
        let text = super::recovery_notice_text(&report).expect("a notice");
        assert!(text.contains("Put back the real Data folder of skyrim-se."));
        assert!(text.contains("A tool swap was not put back: needs a hand."));
    }

    /// A database the migration refuses stops startup, and the window that was about to open
    /// closes with it: what the player reads is this dialog, so it has to carry the whole chain
    /// the migration reported and not just "the step failed".
    #[test]
    fn the_startup_error_the_player_reads_names_the_rows_that_stopped_it() {
        let error = anyhow::anyhow!(
            "rows that would be given another game's instance when the instance tables are \
             merged: instance_pack_gaps row 2 (instance 'skyrim-pack') has no user_instances row, \
             and game_instances has an instance with that id ('Riften')"
        )
        .context(
            "local_state.db migration v31 (one instance identity table) failed; version 30 is \
             still recorded",
        )
        .context("Failed to initialize core context");

        let message = super::fatal_startup_message(&error);
        assert!(
            message.contains("Agora could not start"),
            "the dialog says what happened: {message}"
        );
        assert!(
            message.contains("instance_pack_gaps row 2"),
            "the dialog names the row: {message}"
        );
        assert!(
            message.contains("Riften"),
            "and the instance that would have taken it: {message}"
        );
    }
}
