//! `agora-core`'s integration tests, in one test binary.
//!
//! Cargo builds every file directly under `tests/` as its own executable, each linking this crate
//! and its whole dependency tree, so a hundred small files meant a hundred links per test build.
//! The files that can share a process live here, as modules; a test in `tests/it/library.rs` is
//! named `it::library::<test>`.
//!
//! A file stays its own binary when it changes state the whole process shares, because `cargo test`
//! runs a binary's tests as threads of one process and two such files in one binary would race:
//!
//! - an environment variable (`set_var`, `remove_var`) or the working directory
//!   (`set_current_dir`);
//! - a `static` in the code under test that the file writes, or asserts on while another file
//!   writes it: the process-wide network proxy, the connectivity snapshot, the process-wide
//!   network gate.

// The shared fixtures live in `tests/common/`, which is not a test target of its own. One `mod`
// here serves every module below, which reach them as `crate::common::...`.
#[path = "../common/mod.rs"]
mod common;

// `common/dll.rs` is not declared inside `common/mod.rs`; it is invented PE files for the SKSE
// inspector tests only, so it is declared here for the same reason.
#[path = "../common/dll.rs"]
mod dll;

mod catalog_install;
mod content_fomod;
mod content_fomod_adversarial;
mod content_store;
mod content_store_adversarial;
mod content_store_batch;
mod content_store_conversion;
mod content_store_foundation;
mod content_store_gc;
mod content_thunderstore;
mod crash_analyze;
mod crash_autofind;
mod crash_builtin;
mod crash_community_pack;
mod crash_creation_engine;
mod crash_creation_engine_instance;
mod crash_creation_engine_rules;
mod crash_engine;
mod crash_history;
mod crash_inspector;
mod crash_live_catch_up;
mod crash_live_facts;
mod crash_live_storage;
mod crash_pack_loading;
mod crash_parsers;
mod crash_save_risk;
mod crash_skse_inspector;
mod crash_supplied;
#[cfg(windows)]
mod cyberpunk_platform;
mod db_safety;
mod download_watch;
mod error_codes;
mod game_api_contract;
mod game_base;
mod game_deploy_adversarial;
mod game_deploy_final_review;
mod game_deploy_incremental;
mod game_deploy_speed;
mod game_deploy_speed_bench;
mod game_discovery;
mod game_discovery_probes;
mod game_ini_probes;
mod game_instance;
mod game_instance_actions;
mod game_launch_plan_count;
mod game_load_order_plan_count;
mod game_mod_ini;
mod game_mod_ini_review;
mod game_registry;
mod game_snapshot;
mod gate_per_context;
mod instance_identity_migration;
mod instance_identity_writes;
#[cfg(windows)]
mod launch_checks_plan_count;
mod library;
mod library_games;
mod lock_manager_across_processes;
mod network_gate_enforcement;
mod official_plugins;
mod package_ownership;
mod path_rules;
mod plat_launch;
mod plugin_dependencies;
mod plugin_game_packages;
mod plugin_platform;
mod plugin_platform_e2e;
mod recovery_report;
mod retired_mcp_data;
mod retired_scope;
mod review_argon_crash;
mod review_fable_foundations_locks;
mod review_store_convert;
mod review_store_core;
mod session_exit;
mod settings_cache;
mod settings_redirect;
mod settings_writes;
mod test_seams;
