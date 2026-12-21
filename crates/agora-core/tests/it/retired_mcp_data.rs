//! The MCP server was retired on 2026-12-20 (BACKLOG.md, "AI paths review"): the
//! desktop HTTP listener, the CLI stdio transport and the game package's dispatcher
//! are gone, and the `ai_mcp_enabled` / `mcp_bearer_token` settings are no longer
//! declared. A `local_state.db` written before that retirement still opens: the
//! `mcp_approval_grants` table is kept (old migrations are never edited), the stale
//! settings rows stay on disk unread, and every remaining setting reads normally.
//!
//! The database here is the whole old shape, not only the changed table: schema 30
//! with rows across the instance, launch, crash and plugin tables, the way
//! `instance_identity_migration.rs` builds its corpus, plus the retired
//! integration's rows.

use std::path::{Path, PathBuf};

use agora_core::db::{
    init_local_state_db, local_state_connection, run_migrations_to, LOCAL_STATE_SCHEMA_VERSION,
};
use agora_core::settings_registry;
use rusqlite::Connection;

/// A database holding the shape an old release wrote, with rows in the tables a
/// real setup fills, including the retired MCP integration's rows.
fn old_database(dir: &Path) -> PathBuf {
    let path = dir.join("local_state.db");
    std::fs::create_dir_all(dir).unwrap();
    let conn = Connection::open(&path).unwrap();
    run_migrations_to(&conn, 30).unwrap();
    conn.execute_batch(
        "INSERT INTO user_instances
             (instance_id, name, minecraft_version, loader, loader_version, created_at,
              jvm_memory_mb)
         VALUES ('mc-pack', 'Sky Factory', '1.21', 'fabric', '0.16.0',
                 '2026-01-01T00:00:00Z', 6144);

         INSERT INTO game_instances (instance_id, game, name, base_json, created_at,
                                     total_play_ms, last_played_at)
         VALUES ('skyrim-pack', 'skyrim-se', 'Riften', '{\"Unpinned\":{\"install\":\"steam:1\",\
                 \"reason\":\"test\"}}', '2026-02-02T00:00:00Z', 9000,
                 '2026-02-03T00:00:00Z');

         INSERT INTO instance_imports
             (instance_id, launcher_kind, installation_key, source_instance_key, source_path,
              source_fingerprint, imported_at, updated_at)
         VALUES ('mc-pack', 'curseforge', 'install-1', 'source-1', 'C:/elsewhere/pack',
                 'fingerprint', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO instance_import_files (instance_id, relative_path, sha256, size)
         VALUES ('mc-pack', 'mods/a.jar', 'abc', 12);
         INSERT INTO instance_pack_files (instance_id, relative_path, sha256, size)
         VALUES ('mc-pack', 'mods/a.jar', 'abc', 12);
         INSERT INTO instance_pack_gaps (instance_id, filename, display_name, status)
         VALUES ('mc-pack', 'b.jar', 'Bee', 'missing');
         INSERT INTO instance_update_cache (instance_id, updates_json, checked_at)
         VALUES ('mc-pack', '[]', '2026-01-02T00:00:00Z');
         INSERT INTO launch_history (instance_id, started_at, outcome)
         VALUES ('mc-pack', '2026-01-03T00:00:00Z', 'ok');
         INSERT INTO launch_manifests (instance_id, hash, data, raw_len)
         VALUES ('mc-pack', 'hash-1', X'00', 1);
         INSERT INTO session_answers (session_id, instance_id, created_at, answer_json)
         VALUES ('session-1', 'mc-pack', '2026-01-03T00:00:00Z', '{}');
         INSERT INTO crash_log_results
             (instance_id, content_hash, source_id, plugin_id, name, relative_path,
              analyzed_at, record_json)
         VALUES ('mc-pack', 'hash-1', 'src', 'plugin', 'Crash', 'crash.txt',
                 '2026-01-03T00:00:00Z', '{}');
         INSERT INTO crash_save_backups (session_id, instance_id, backup_id, created_at)
         VALUES ('session-1', 'mc-pack', 'backup-1', '2026-01-03T00:00:00Z');
         INSERT INTO plugin_load_order_rules (instance_id, list_id, item, after_item)
         VALUES ('mc-pack', 'plugins', 'b.jar', 'a.jar');
         INSERT INTO plugin_installs
             (plugin_id, version, manifest_json, source_kind, install_dir, installed_at,
              updated_at)
         VALUES ('example', '1.0.0', '{}', 'dev', 'plugins/example', '2026-01-01T00:00:00Z',
                 '2026-01-01T00:00:00Z');
         INSERT INTO plugin_storage (plugin_id, kind, instance_id, key, value_json)
         VALUES ('example', 'kv', '', 'greeting', '\"hi\"');
         INSERT INTO instance_import_jobs
             (job_id, instance_id, launcher_kind, source_instance_key, staging_path,
              final_path, state, plan_fingerprint, created_at, updated_at)
         VALUES ('job-1', 'not-registered-yet', 'curseforge', 'key-1', 'staging', 'final',
                 'planned', 'fingerprint', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

         -- Ordinary settings an old setup carried, alongside the two whose keys
         -- the retirement removed from the registry. The stale rows stay on disk.
         INSERT INTO user_settings (key, value_json) VALUES
             ('modrinth_enabled', 'true'),
             ('launch_mode', '\"delegation\"'),
             ('mojang_launcher_path', '\"C:/ Games/Mojang\"'),
             ('ai_mcp_enabled', 'true'),
             ('mcp_bearer_token', '\"0123456789abcdef0123456789abcdef\"');

         -- The retired integration's grants, kept with the table.
         INSERT INTO mcp_approval_grants (tool_name, instance_id, state, granted_at)
         VALUES ('disable_mod', 'mc-pack', 'always_allow', '2026-01-04T00:00:00Z');
         INSERT INTO mcp_approval_grants (tool_name, instance_id, state, granted_at)
         VALUES ('enable_mod', 'mc-pack', 'always_deny', '2026-01-05T00:00:00Z');",
    )
    .unwrap();
    drop(conn);
    path
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn version(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

fn raw_setting(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value_json FROM user_settings WHERE key = ?1",
        [key],
        |row| row.get(0),
    )
    .ok()
}

#[test]
fn a_pre_retirement_database_still_opens_and_every_remaining_setting_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let path = old_database(tmp.path());

    // The real startup path: integrity check, backup, ordered migrations, seeding.
    init_local_state_db(&path).expect("a database from before the retirement opens");

    let conn = local_state_connection(&path).unwrap();
    assert_eq!(version(&conn), LOCAL_STATE_SCHEMA_VERSION);

    // The retired table is kept, with its rows, not dropped.
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM mcp_approval_grants"), 2);
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM mcp_approval_grants WHERE tool_name = 'disable_mod' \
             AND instance_id = 'mc-pack' AND state = 'always_allow'"
        ),
        1
    );

    // The stale settings rows are still on disk, untouched, and no longer declared.
    assert_eq!(
        raw_setting(&conn, "ai_mcp_enabled").as_deref(),
        Some("true")
    );
    assert_eq!(
        raw_setting(&conn, "mcp_bearer_token").as_deref(),
        Some("\"0123456789abcdef0123456789abcdef\"")
    );
    assert!(!settings_registry::is_registered("ai_mcp_enabled"));
    assert!(!settings_registry::is_registered("mcp_bearer_token"));

    // Every remaining setting reads without error, the way the app reads it.
    for key in settings_registry::declared_keys() {
        settings_registry::read(&conn, key)
            .unwrap_or_else(|e| panic!("declared setting {key} failed to read: {e}"));
    }

    // And the values the old database carried read back correctly.
    assert_eq!(
        settings_registry::read(&conn, "modrinth_enabled").unwrap(),
        Some(serde_json::json!(true))
    );
    assert_eq!(
        settings_registry::read(&conn, "launch_mode").unwrap(),
        Some(serde_json::json!("delegation"))
    );

    // The old rows in the other tables survived the migrations too.
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM instances"), 2);
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM launch_history WHERE instance_id = 'mc-pack'"
        ),
        1
    );
}
