//! End-to-end smoke: spawn the built `arachne` binary, point it at a
//! fresh `ARACHNE_CLI_HOME` tempdir, drive a project round-trip, then
//! assert stdout/stderr.
//!
//! Run with: `cargo test -p arachne-cli --test cli_smoke -- --nocapture`

use std::process::Command;

fn arachne_bin() -> std::path::PathBuf {
    // `cargo test` exposes the `[[bin]]` path via `CARGO_BIN_EXE_<name>`.
    // Fall back to `<target_dir>/debug/arachne[.exe]` only when that
    // variable isn't set (manual `cargo run --bin` workflows).
    if let Some(path) = option_env!("CARGO_BIN_EXE_arachne") {
        return std::path::PathBuf::from(path);
    }
    let target_dir = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".into());
    let bin_name = if cfg!(windows) {
        "arachne.exe"
    } else {
        "arachne"
    };
    let mut path = std::path::PathBuf::from(target_dir);
    path.push("debug");
    path.push(bin_name);
    path
}

fn run_arachne(extra: &[&str], cli_home: &std::path::Path) -> (String, String, i32) {
    let out = Command::new(arachne_bin())
        .args(extra)
        .env("ARACHNE_CLI_HOME", cli_home)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "warn")
        .output()
        .expect("spawn arachne");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (stdout, stderr, out.status.code().unwrap_or(-1))
}

fn fresh_home() -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!("arachne-cli-smoke-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    home
}

#[test]
fn help_exits_zero() {
    let home = fresh_home();
    let (stdout, _stderr, code) = run_arachne(&["--help"], &home);
    std::fs::remove_dir_all(&home).ok();
    assert_eq!(code, 0, "--help should exit 0");
    assert!(stdout.contains("Usage: arachne"));
    assert!(stdout.contains("session"));
    assert!(stdout.contains("project"));
}

#[test]
fn session_help_lists_all_v1_verbs() {
    let home = fresh_home();
    let (stdout, _stderr, code) = run_arachne(&["session", "--help"], &home);
    std::fs::remove_dir_all(&home).ok();
    assert_eq!(code, 0);
    for verb in &[
        "ls", "show", "msg", "stream", "stop", "fork", "delete", "provider", "messages", "diff",
    ] {
        assert!(stdout.contains(verb), "session --help missing verb {verb}");
    }
}

#[test]
fn project_add_then_ls_round_trip_via_binary() {
    let home = fresh_home();
    let scratch = std::env::temp_dir().join(format!("smoke-scratch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&scratch).unwrap();

    let (_, stderr_add, code_add) = run_arachne(
        &[
            "project",
            "add",
            scratch.to_str().unwrap(),
            "--name",
            "smoke",
        ],
        &home,
    );
    assert_eq!(code_add, 0, "project add failed: {stderr_add}");

    let (stdout_ls, _, code_ls) = run_arachne(&["-o", "json", "project", "ls"], &home);
    assert_eq!(code_ls, 0, "project ls failed");
    serde_json::from_str::<serde_json::Value>(&stdout_ls)
        .expect("root -o json should produce JSON");
    let dir_name = scratch.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        stdout_ls.contains(&dir_name),
        "ls output should mention scratch dir name {dir_name}; got: {stdout_ls}"
    );

    let (stdout_table, stderr_table, code_table) =
        run_arachne(&["project", "ls", "-o", "table"], &home);
    assert_eq!(code_table, 0, "project ls failed: {stderr_table}");
    assert!(stdout_table.starts_with("ID"), "got: {stdout_table}");

    let (stdout_root_table, stderr_root_table, code_root_table) =
        run_arachne(&["-o", "table", "project", "ls"], &home);
    assert_eq!(code_root_table, 0, "project ls failed: {stderr_root_table}");
    assert!(
        stdout_root_table.starts_with("ID"),
        "got: {stdout_root_table}"
    );

    let (_, stderr_rm, code_rm) = run_arachne(&["project", "remove", "smoke"], &home);
    assert_eq!(code_rm, 0, "remove failed: {stderr_rm}");

    std::fs::remove_dir_all(&scratch).ok();
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn unknown_project_remove_exits_nonzero() {
    let home = fresh_home();
    let (_, _stderr, code) = run_arachne(&["project", "remove", "does-not-exist"], &home);
    std::fs::remove_dir_all(&home).ok();
    assert_ne!(code, 0, "remove on unknown project should exit non-zero");
}

#[test]
fn arachne_cli_home_override_creates_data_dir() {
    // Pass `ARACHNE_CLI_HOME` pointing somewhere unique; `project ls`
    // should create the same storage roots as the desktop app.
    let home = fresh_home();
    let (_, _, code) = run_arachne(&["session", "ls", "-o", "json"], &home);
    assert_eq!(code, 0);

    let db = home.join("arachne.sqlite");
    assert!(db.exists(), "ARACHNE_CLI_HOME should have produced {db:?}");
    assert!(home.join("conversations").is_dir());
    assert!(home.join("snapshots").is_dir());
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn stubbed_session_commands_exit_nonzero() {
    let home = fresh_home();
    for args in [
        &["session", "msg", "session-id", "hello"][..],
        &["session", "stream", "session-id", "hello"][..],
        &["session", "stop", "session-id"][..],
        &["session", "fork", "session-id"][..],
    ] {
        let (_, stderr, code) = run_arachne(args, &home);
        assert_ne!(code, 0, "{args:?} unexpectedly succeeded");
        assert!(stderr.contains("not yet implemented"), "got: {stderr}");
    }
    std::fs::remove_dir_all(&home).ok();
}
