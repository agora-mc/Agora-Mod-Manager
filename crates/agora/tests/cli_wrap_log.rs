//! `agora games wrap-log`: what the wrapper did, from its own log.
//!
//! Each test runs the compiled `agora` binary against a temporary `--data-dir`, with the log
//! written the way the wrapper writes it, no terminal and no network.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const AGORA_BIN: &str = env!("CARGO_BIN_EXE_agora");

fn agora(data_dir: &Path, args: &[&str]) -> Output {
    Command::new(AGORA_BIN)
        .arg("--data-dir")
        .arg(data_dir)
        .args(args)
        .env_remove("AGORA_TEST_MSA_CREDENTIALS_JSON")
        .stdin(Stdio::null())
        .output()
        .expect("run agora")
}

fn data_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary data folder")
}

/// Two entries, written the way `agora games wrap` writes them: a timestamped header, then one line
/// per fact.
fn write_two_entries(dir: &Path) {
    let log = agora_core::wrap_log::WrapLog::at(dir.join("logs").join("wrap.log"));
    let mut first = log.start("2026-12-03T19:10:11Z");
    first.line("command", "SkyrimSE.exe, 1 argument(s)");
    first.line(
        "instance",
        "none, no pending launch and no default instance for this game",
    );
    first.line(
        "result",
        "ran untouched: no pending launch and no default instance",
    );
    first.line("exit", "0");
    let mut second = log.start("2026-12-03T19:20:00Z");
    second.line("command", "SkyrimSE.exe, 1 argument(s)");
    second.line("instance", "'skyrim-one', a pending launch from 2s ago");
    second.line("result", "view mounted (kernel overlayfs with userxattr)");
    second.line("exit", "0");
}

#[test]
fn a_data_folder_the_wrapper_never_ran_in_says_so_and_exits_zero() {
    let tmp = data_dir();
    let output = agora(tmp.path(), &["games", "wrap-log"]);
    assert!(
        output.status.success(),
        "a missing log is not an error: exited {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Agora has not wrapped a game yet."), "{text}");
    assert!(
        text.contains(
            &tmp.path()
                .join("logs")
                .join("wrap.log")
                .display()
                .to_string()
        ),
        "the message says where the log will be:\n{text}"
    );
}

#[test]
fn the_last_entries_and_the_log_path_are_printed() {
    let tmp = data_dir();
    write_two_entries(tmp.path());
    let output = agora(tmp.path(), &["games", "wrap-log"]);
    assert!(output.status.success(), "{:?}", output.status.code());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains(
            &tmp.path()
                .join("logs")
                .join("wrap.log")
                .display()
                .to_string()
        ),
        "the path is printed:\n{text}"
    );
    assert!(
        text.contains("instance: 'skyrim-one', a pending launch from 2s ago"),
        "the newest run is printed:\n{text}"
    );
    assert!(
        text.contains("result: ran untouched: no pending launch and no default instance"),
        "the run before it is printed too, because three are shown by default:\n{text}"
    );
    assert!(
        text.contains("2026-12-03T19:20:00Z agora games wrap"),
        "an entry keeps its header:\n{text}"
    );
}

#[test]
fn lines_chooses_how_many_entries_print() {
    let tmp = data_dir();
    write_two_entries(tmp.path());
    let output = agora(tmp.path(), &["games", "wrap-log", "--lines", "1"]);
    assert!(output.status.success(), "{:?}", output.status.code());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("view mounted"), "{text}");
    assert!(
        !text.contains("ran untouched"),
        "--lines 1 shows only the last run:\n{text}"
    );
}

#[test]
fn json_prints_the_path_and_every_entry() {
    let tmp = data_dir();
    write_two_entries(tmp.path());
    let output = agora(tmp.path(), &["--json", "games", "wrap-log"]);
    assert!(output.status.success(), "{:?}", output.status.code());
    let out: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("the output is JSON");
    assert_eq!(
        out["path"],
        tmp.path()
            .join("logs")
            .join("wrap.log")
            .display()
            .to_string()
    );
    let entries = out["entries"].as_array().expect("entries is a list");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1]["at"], "2026-12-03T19:20:00Z");
    assert!(entries[1]["text"]
        .as_str()
        .expect("the entry is text")
        .contains("view mounted"));
}
