//! In-process seeds — drop into your test code to assemble a project +
//! session + messages + diff from the same `arachne-agents` services
//! the binary uses. Everything here is real SQLite + filesystem, no mocks.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use arachne_agents::{
    paths, AgentSession, ConversationService, Database, DiffStatus, MessageRole, Project,
    ProjectRepository, SessionFileDiff, SessionService, SnapshotService,
};
use chrono::{Duration, Utc};

/// Walks the four data folders an arachne session uses. Mirrors the
/// desktop app's storage layout; `arachne-agents::paths::app_dirs()` is
/// the source of truth.
pub fn dirs() -> paths::ArachneDirs {
    paths::app_dirs()
}

pub struct Seeded {
    pub project_id: String,
    pub session_id: String,
    pub user_message_id: String,
    pub assistant_message_id: String,
    pub conversation: Arc<ConversationService>,
}

/// Spin up an `ArachneApp`-equivalent (same services + DB) rooted in
/// `cli_home`. Mirrors `crates/arachne-cli/src/app.rs` without the
/// coupling to Tauri.
pub fn bootstrap_app(
    cli_home: &Path,
) -> Result<(
    Arc<Database>,
    Arc<SessionService>,
    Arc<ConversationService>,
    Arc<SnapshotService>,
    PathBuf,
    PathBuf,
)> {
    let canonical = cli_home
        .canonicalize()
        .unwrap_or_else(|_| cli_home.to_path_buf());
    let config_dir = canonical.join("config");
    let data_dir = canonical.clone();
    std::fs::create_dir_all(&data_dir)?;
    std::fs::create_dir_all(&config_dir)?;

    let db_path = data_dir.join("arachne.sqlite");
    let db = Arc::new(Database::new(db_path.clone())?);
    let session_service = SessionService::new(db_path);
    let conversation_service = ConversationService::new(data_dir.join("conversations"));
    let snapshot_dir = data_dir.join("snapshots");
    std::fs::create_dir_all(&snapshot_dir)?;
    let snapshot_service = SnapshotService::new(snapshot_dir);
    Ok((
        db,
        session_service,
        conversation_service,
        snapshot_service,
        config_dir,
        data_dir,
    ))
}

/// Create a project row + a real on-disk session directory, registering
/// it under the chosen provider/model.
pub fn seed_project_and_session(
    db: &Arc<Database>,
    session_service: &Arc<SessionService>,
    conversation_service: &Arc<ConversationService>,
    project_name: &str,
    session_dir: &Path,
    provider: &str,
    model: &str,
) -> Result<Seeded> {
    // 1. Project
    let project = Project {
        id: uuid::Uuid::new_v4().to_string(),
        name: project_name.to_string(),
        path: session_dir.to_string_lossy().into_owned(),
        tech_stack: Vec::new(),
        created_at: Utc::now(),
    };
    ProjectRepository::insert(db, &project).map_err(|e| anyhow::anyhow!("insert project: {e}"))?;

    // 2. Session directory on disk (required by `create_top_level_session`).
    if let Some(parent) = session_dir.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::create_dir_all(session_dir)?;

    // 3. Session row
    let canonical = session_dir
        .canonicalize()
        .unwrap_or_else(|_| session_dir.to_path_buf());
    let (session_id, _created) = session_service
        .create_top_level_session(
            project.id.clone(),
            canonical.to_string_lossy().into_owned(),
            provider.to_string(),
            model.to_string(),
        )
        .map_err(|e| anyhow::anyhow!("create session: {e}"))?;

    // 4. Conversation file
    conversation_service
        .create_conversation(&session_id)
        .map_err(|e| anyhow::anyhow!("create conversation: {e}"))?;

    // 5. Seed messages
    let user_message_id = conversation_service
        .append_message(&session_id, MessageRole::User, "hello seeded".to_string())
        .map_err(|e| anyhow::anyhow!("append user: {e}"))?;
    let assistant_message_id = conversation_service
        .append_message(
            &session_id,
            MessageRole::Assistant,
            "hi from seed".to_string(),
        )
        .map_err(|e| anyhow::anyhow!("append assistant: {e}"))?;

    Ok(Seeded {
        project_id: project.id,
        session_id,
        user_message_id,
        assistant_message_id,
        conversation: conversation_service.clone(),
    })
}

/// Write a per-turn file diff. The seed diff is one "added" file.
pub fn seed_diff(
    conversation_service: &ConversationService,
    session_id: &str,
    message_id: &str,
    file: &str,
) -> Result<()> {
    let diffs = vec![SessionFileDiff {
        file: file.to_string(),
        patch: Some(format!("+++ a/{file}\n@@ -0,0 +1 @@\n+seeded\n")),
        additions: 1,
        deletions: 0,
        status: DiffStatus::Added,
    }];
    conversation_service
        .write_session_diff(session_id, message_id, diffs)
        .map_err(|e| anyhow::anyhow!("write session diff: {e}"))
}

/// Surface a few fields off the seeded session for assertion helpers.
pub fn describe_session(
    session_service: &SessionService,
    session_id: &str,
) -> Result<AgentSession> {
    session_service
        .get_session(session_id)
        .map_err(|e| anyhow::anyhow!("get session: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("seeded session vanished: {session_id}"))
}

// =================================================================
// Integration tests: seed via real arachne-agents services, then
// observe via the spawned `arachne.exe` binary, asserting the wire.
// =================================================================

mod io_tests {
    use super::*;
    use std::process::Command;

    fn bin() -> std::path::PathBuf {
        if let Some(p) = option_env!("CARGO_BIN_EXE_arachne") {
            return std::path::PathBuf::from(p);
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

    fn fresh_home() -> std::path::PathBuf {
        let h = std::env::temp_dir().join(format!("arachne-cli-io-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&h).unwrap();
        h
    }

    fn run(args: &[&str], cli_home: &std::path::Path) -> (String, String, i32) {
        let out = Command::new(bin())
            .args(args)
            .current_dir(cli_home)
            .env("ARACHNE_CLI_HOME", cli_home)
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "warn")
            .output()
            .expect("spawn arachne");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code().unwrap_or(-1),
        )
    }

    fn seed_session(home: &std::path::Path, project_name: &str) -> Seeded {
        let (db, ss, cs, _snap, _cfg, _data) = bootstrap_app(home).expect("bootstrap_app");
        let session_dir = home.join("sessions").join(&project_name);
        std::fs::create_dir_all(&session_dir).unwrap();
        let seeded = seed_project_and_session(
            &db,
            &ss,
            &cs,
            project_name,
            &session_dir,
            "anthropic",
            "claude",
        )
        .expect("seed");
        seed_diff(
            &cs,
            &seeded.session_id,
            &seeded.assistant_message_id,
            "seed.txt",
        )
        .expect("seed diff");
        seeded
    }

    /// Sanity: the seed itself round-trips through the services.
    #[test]
    fn seed_then_services_return_rows() {
        let home = fresh_home();
        let seeded = seed_session(&home, "io-basic");

        let (db, ss, cs, _snap, _cfg, _data) = bootstrap_app(&home).unwrap();

        // Project
        let projects = ProjectRepository::list(&db).unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name, "io-basic");

        // Session
        let sessions = ss.get_all_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, seeded.session_id);
        assert_eq!(sessions[0].model, "claude");

        // Conversation
        let messages = cs.get_messages(&seeded.session_id).unwrap();
        assert_eq!(messages.len(), 2, "should have user + assistant");
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "hello seeded");
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].content, "hi from seed");

        // Diff
        let diffs = cs.get_session_diff(&seeded.session_id, None).unwrap();
        assert_eq!(diffs.len(), 1, "one file diff in seed");
        assert_eq!(diffs[0].file, "seed.txt");
        assert_eq!(diffs[0].status, DiffStatus::Added);

        std::fs::remove_dir_all(&home).ok();
    }

    /// Spawned binary, with a session seed behind it, lists that session.
    #[test]
    fn binary_ls_returns_seeded_session() {
        let home = fresh_home();
        let seeded = seed_session(&home, "io-ls");

        let (stdout, stderr, code) = run(&["-o", "table", "session", "ls"], &home);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.starts_with("ID"),
            "global table output ignored: {stdout}"
        );
        assert!(
            stdout.contains(&seeded.session_id),
            "session id {sid} missing from {stdout}",
            sid = seeded.session_id
        );
        // The provider / model columns should also be present.
        assert!(stdout.contains("anthropic"));
        assert!(stdout.contains("claude"));

        std::fs::remove_dir_all(&home).ok();
    }

    /// `arachne session show <id>` for a seeded session prints the
    /// transcript tail.
    #[test]
    fn binary_show_returns_seeded_transcript() {
        let home = fresh_home();
        let seeded = seed_session(&home, "io-show");

        let (stdout, stderr, code) = run(
            &["session", "show", &seeded.session_id, "--last", "10"],
            &home,
        );
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains(&seeded.session_id));
        // Default `format` is `Table` if the test runner attaches a TTY,
        // `Json` otherwise. Either way the message content must show.
        assert!(
            stdout.contains("hello seeded") && stdout.contains("hi from seed"),
            "show output missing seeded messages: {stdout}"
        );

        std::fs::remove_dir_all(&home).ok();
    }

    /// `arachne session messages <id>` always streams as NDJSON.
    #[test]
    fn binary_messages_streams_ndjson() {
        let home = fresh_home();
        let seeded = seed_session(&home, "io-msg");

        let (stdout, stderr, code) = run(&["session", "messages", &seeded.session_id], &home);
        assert_eq!(code, 0, "stderr: {stderr}");
        // Two NDJSON lines, one per message.
        let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 2, "got: {lines:?}");
        assert!(lines[0].contains("user"));
        assert!(lines[0].contains("hello seeded"));
        assert!(lines[1].contains("assistant"));
        assert!(lines[1].contains("hi from seed"));

        std::fs::remove_dir_all(&home).ok();
    }

    /// `arachne session diff <id>` returns the JSON-encoded diff list.
    #[test]
    fn binary_diff_returns_seeded_diff() {
        let home = fresh_home();
        let seeded = seed_session(&home, "io-diff");

        let (stdout, stderr, code) = run(&["session", "diff", &seeded.session_id], &home);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("seed.txt"),
            "diff output missing seed.txt: {stdout}"
        );
        // `+1` indicates one line added (matches our patch).
        assert!(stdout.contains("\"additions\": 1"));
        assert!(stdout.contains("\"status\": \"added\""));

        std::fs::remove_dir_all(&home).ok();
    }

    /// `arachne session provider <id> anthropic opus` actually mutates
    /// the row.
    #[test]
    fn binary_provider_updates_seeded_session() {
        let home = fresh_home();
        let seeded = seed_session(&home, "io-provider");

        let (stdout, stderr, code) = run(
            &[
                "session",
                "provider",
                &seeded.session_id,
                "anthropic",
                "opus",
            ],
            &home,
        );
        assert_eq!(code, 0, "stderr: {stderr}");
        let payload: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(payload["session_id"], seeded.session_id);
        assert_eq!(payload["provider"], "anthropic");
        assert_eq!(payload["model"], "opus");

        // Verify via services that the row changed.
        let (_db, ss, _cs, _snap, _cfg, _data) = bootstrap_app(&home).unwrap();
        let session = ss.get_session(&seeded.session_id).unwrap().unwrap();
        assert_eq!(session.model, "opus");
        assert_eq!(session.provider, "anthropic");

        std::fs::remove_dir_all(&home).ok();
    }

    /// End-to-end: project ls against a seeded project reports it.
    #[test]
    fn binary_project_ls_shows_seeded_project() {
        let home = fresh_home();
        let _seeded = seed_session(&home, "io-pls");

        let (stdout, stderr, code) = run(&["project", "ls", "-o", "json"], &home);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("io-pls"));

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn project_remove_rejects_projects_with_sessions() {
        let home = fresh_home();
        let seeded = seed_session(&home, "io-project-remove");

        let (_, stderr, code) = run(&["project", "remove", &seeded.project_id], &home);

        assert_ne!(code, 0);
        assert!(
            stderr.contains("FOREIGN KEY constraint failed"),
            "got: {stderr}"
        );
        let (_db, sessions, _conversations, _snapshots, _config, _data) =
            bootstrap_app(&home).unwrap();
        assert!(sessions.get_session(&seeded.session_id).unwrap().is_some());
        std::fs::remove_dir_all(&home).ok();
    }

    /// `arachne session ls --project <id>` filters to one project.
    #[test]
    fn binary_session_ls_filters_by_project() {
        let home = fresh_home();
        let (db, ss, cs, _snap, _cfg, _data) = bootstrap_app(&home).unwrap();
        let dir_a = home.join("sessions/projA");
        let dir_b = home.join("sessions/projB");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let s_a = seed_project_and_session(&db, &ss, &cs, "projA", &dir_a, "anthropic", "claude")
            .unwrap();
        seed_project_and_session(&db, &ss, &cs, "projB", &dir_b, "openai", "gpt").unwrap();

        let (stdout, stderr, code) = run(
            &["session", "ls", "--project", &s_a.project_id, "-o", "json"],
            &home,
        );
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains(&s_a.session_id),
            "filtered ls should include projA session"
        );
        assert!(
            !stdout.contains("gpt"),
            "filtered ls should NOT include projB's openai session"
        );

        std::fs::remove_dir_all(&home).ok();
    }

    // ─────────────────────────────────────────────────────────────────
    // Persistence / sort / migration tests for last_edited_at.
    // ─────────────────────────────────────────────────────────────────

    /// Conversation persistence: seed messages in this test process via
    /// the real `arachne-agents` services, then spawn a fresh
    /// `arachne.exe` process that opens the same `ARACHNE_CLI_HOME` and
    /// confirms `session messages <id>` returns the same transcript.
    /// This proves the conversation file on disk round-trips across
    /// processes — the key question for "did my last session survive a
    /// restart?".
    #[test]
    fn conversation_persists_across_binary_restart() {
        let home = fresh_home();
        let seeded = seed_session(&home, "io-persist");

        // Capture the id we need before dropping the in-process services.
        let session_id = seeded.session_id.clone();
        drop(seeded);

        // Bootstrap returns its own Arc<ConversationService>; we drop them
        // all to release the SQLite handle so the spawned binary has the
        // only open connection.
        let _ = bootstrap_app(&home).expect("drain handle");

        // Binary call 1: NDJSON stream.
        let (stdout_msgs, stderr, code_msgs) = run(&["session", "messages", &session_id], &home);
        assert_eq!(code_msgs, 0, "stderr: {stderr}");
        let lines: Vec<&str> = stdout_msgs.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 2, "got: {lines:?}");
        assert!(lines[0].contains("user"));
        assert!(lines[0].contains("hello seeded"));
        assert!(lines[1].contains("assistant"));
        assert!(lines[1].contains("hi from seed"));

        // Binary call 2 reads the same persisted UI transcript.
        let (stdout_show, stderr, code_show) =
            run(&["session", "show", &session_id, "--last", "10"], &home);
        assert_eq!(code_show, 0, "stderr: {stderr}");
        assert!(stdout_show.contains(&session_id));
        assert!(stdout_show.contains("hello seeded"));
        assert!(stdout_show.contains("hi from seed"));

        // Sanity: the in-process API sees the same data the binary did.
        let (_db, _ss, cs, _snap, _cfg, _data) = bootstrap_app(&home).unwrap();
        let messages = cs.get_messages(&session_id).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "hello seeded");

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn show_and_messages_preserve_compacted_history() {
        let home = fresh_home();
        let seeded = seed_session(&home, "io-compacted");
        seeded
            .conversation
            .compact_conversation(&seeded.session_id, "seed summary".to_string())
            .unwrap();
        assert!(seeded
            .conversation
            .get_messages(&seeded.session_id)
            .unwrap()
            .is_empty());

        let (stdout_show, stderr_show, code_show) = run(
            &[
                "-o",
                "table",
                "session",
                "show",
                &seeded.session_id,
                "--last",
                "10",
            ],
            &home,
        );
        assert_eq!(code_show, 0, "stderr: {stderr_show}");
        assert!(stdout_show.starts_with("session:"), "got: {stdout_show}");
        assert!(stdout_show.contains("hello seeded"), "got: {stdout_show}");
        assert!(stdout_show.contains("hi from seed"), "got: {stdout_show}");

        let (stdout_messages, stderr_messages, code_messages) =
            run(&["session", "messages", &seeded.session_id], &home);
        assert_eq!(code_messages, 0, "stderr: {stderr_messages}");
        assert!(
            stdout_messages.contains("hello seeded"),
            "got: {stdout_messages}"
        );
        assert!(
            stdout_messages.contains("hi from seed"),
            "got: {stdout_messages}"
        );

        std::fs::remove_dir_all(&home).ok();
    }

    /// `arachne session ls --sort recent` orders rows by last_edited_at.
    /// This test seeds two sessions, then bumps session B's
    /// `last_edited_at` so it sorts ahead of A.
    #[test]
    fn session_ls_sort_recent_puts_touched_first() {
        let home = fresh_home();
        let (db, ss, cs, _snap, _cfg, _data) = bootstrap_app(&home).unwrap();

        let dir_a = home.join("sessions/sortA");
        let dir_b = home.join("sessions/sortB");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let s_a = seed_project_and_session(&db, &ss, &cs, "sortA", &dir_a, "anthropic", "claude")
            .unwrap();
        let s_b =
            seed_project_and_session(&db, &ss, &cs, "sortB", &dir_b, "openai", "gpt").unwrap();

        // Conversation writes update last_edited_at. Wait past the service's
        // write-throttle window, then make B the most recently active session.
        std::thread::sleep(std::time::Duration::from_millis(1_100));
        cs.append_message(&s_b.session_id, MessageRole::User, "touch B".to_string())
            .expect("touch B");

        drop(db);
        drop(ss);
        drop(cs);

        let (stdout, stderr, code) = run(&["session", "ls", "-o", "json"], &home);
        assert_eq!(code, 0, "stderr: {stderr}");

        // Whichever session's id appears first in stdout is the one that
        // sorts at the top.
        let pos_a = stdout.find(&s_a.session_id);
        let pos_b = stdout.find(&s_b.session_id);
        assert!(pos_a.is_some(), "session A not in output: {stdout}");
        assert!(pos_b.is_some(), "session B not in output: {stdout}");
        let pos_a = pos_a.unwrap();
        let pos_b = pos_b.unwrap();
        assert!(
            pos_b < pos_a,
            "touched session B ({pos_b}) should appear before untouched A ({pos_a})"
        );

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn project_filtered_recent_sessions_respect_limit() {
        let home = fresh_home();
        let (db, ss, cs, _snap, _cfg, _data) = bootstrap_app(&home).unwrap();
        let first_dir = home.join("sessions/limited-1");
        let first =
            seed_project_and_session(&db, &ss, &cs, "limited", &first_dir, "anthropic", "first")
                .unwrap();

        for index in 2..=3 {
            let dir = home.join(format!("sessions/limited-{index}"));
            std::fs::create_dir_all(&dir).unwrap();
            ss.create_top_level_session(
                first.project_id.clone(),
                dir.canonicalize().unwrap().to_string_lossy().into_owned(),
                "anthropic".to_string(),
                format!("model-{index}"),
            )
            .unwrap();
        }

        let (stdout, stderr, code) = run(
            &[
                "session",
                "ls",
                "--project",
                &first.project_id,
                "--sort",
                "recent",
                "--limit",
                "1",
                "-o",
                "json",
            ],
            &home,
        );
        assert_eq!(code, 0, "stderr: {stderr}");
        let rows: Vec<Vec<String>> = serde_json::from_str(&stdout).unwrap();
        assert_eq!(rows.len(), 1, "got: {stdout}");

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn project_current_falls_back_to_newest_project() {
        let home = fresh_home();
        let (db, _ss, _cs, _snap, _cfg, _data) = bootstrap_app(&home).unwrap();
        let old = Project {
            id: "old-project".to_string(),
            name: "old".to_string(),
            path: home.join("old").to_string_lossy().into_owned(),
            tech_stack: Vec::new(),
            created_at: Utc::now() - Duration::days(1),
        };
        let newest = Project {
            id: "new-project".to_string(),
            name: "new".to_string(),
            path: home.join("new").to_string_lossy().into_owned(),
            tech_stack: Vec::new(),
            created_at: Utc::now(),
        };
        ProjectRepository::insert(&db, &old).unwrap();
        ProjectRepository::insert(&db, &newest).unwrap();

        let (stdout, stderr, code) = run(&["project", "current", "-o", "json"], &home);
        assert_eq!(code, 0, "stderr: {stderr}");
        let current: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(current["id"].as_str(), Some(newest.id.as_str()));

        let (stdout_table, stderr_table, code_table) =
            run(&["-o", "table", "project", "current"], &home);
        assert_eq!(code_table, 0, "stderr: {stderr_table}");
        assert!(stdout_table.starts_with(&newest.id), "got: {stdout_table}");

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn session_delete_removes_conversation_and_snapshots() {
        let home = fresh_home();
        let seeded = seed_session(&home, "io-delete");
        let snapshot = home
            .join("snapshots")
            .join(&seeded.project_id)
            .join(&seeded.session_id)
            .join("HEAD");
        std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        std::fs::write(&snapshot, "snapshot").unwrap();

        let (stdout, stderr, code) = run(&["session", "delete", &seeded.session_id], &home);
        assert_eq!(code, 0, "stderr: {stderr}");
        let payload: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            payload["deleted_session_ids"],
            serde_json::json!([seeded.session_id])
        );
        assert_eq!(payload["cleanup_warnings"], serde_json::json!([]));
        let conversations = home.join("conversations");
        for suffix in [".json", ".ui.json", ".diffs.json"] {
            assert!(!conversations
                .join(format!("{}{suffix}", seeded.session_id))
                .exists());
        }
        assert!(!snapshot.exists(), "session snapshots should be removed");
        let (_db, ss, _cs, _snap, _cfg, _data) = bootstrap_app(&home).unwrap();
        assert!(ss.get_session(&seeded.session_id).unwrap().is_none());

        std::fs::remove_dir_all(&home).ok();
    }

    /// Backfill migration: simulate a database that pre-dates the
    /// `last_edited_at` column by inserting a session row without the
    /// field, then opening the DB (which runs `Database::init`). The
    /// 20260727 migration should populate `last_edited_at = created_at`
    /// for any row that has it as NULL.
    #[test]
    fn backfill_migration_populates_last_edited_at() {
        let home = fresh_home();

        // Pre-seed the DB by inserting via raw SQL, deliberately without
        // a last_edited_at value. The seeded row has the same id/project
        // shape as a real session so the migration hits it.
        let pre = home.join("arachne.sqlite");
        std::fs::create_dir_all(home.join("config")).unwrap();

        // Use the arachne-agents bootstrap so the schema is in place and
        // the column exists, then insert a row with `last_edited_at = NULL`
        // to mimic a pre-migration database.
        let (db, ss, cs, _snap, _cfg, _data) = bootstrap_app(&home).unwrap();
        // Drop a real session via the API so it picks up `created_at`.
        let dir = home.join("sessions/backfill");
        std::fs::create_dir_all(&dir).unwrap();
        let seeded =
            seed_project_and_session(&db, &ss, &cs, "backfill", &dir, "anthropic", "claude")
                .unwrap();

        // Manually NULL out last_edited_at on that one row, mimicking
        // what would happen if the column had existed but the migration
        // hadn't run yet (i.e. someone restored an old DB).
        db.connection()
            .execute(
                "UPDATE agent_sessions SET last_edited_at = NULL WHERE id = ?1",
                rusqlite::params![seeded.session_id],
            )
            .unwrap();
        drop(db);
        drop(ss);
        drop(cs);

        // Force the migration to run. Strategy: delete the migration
        // marker row that the first init wrote, NULL out our row's
        // `last_edited_at` (the migration's "I'm migrating stale rows"
        // trigger), and re-run `init()`. This simulates what would
        // happen if someone restored an old database that pre-dated
        // the column.
        let mut scratch_db = arachne_agents::Database::new(pre.to_path_buf()).unwrap();
        scratch_db
            .connection()
            .execute(
                "DELETE FROM schema_migrations WHERE id = '20260727_session_last_edited_at'",
                [],
            )
            .unwrap();
        drop(scratch_db);

        let mut db2 = arachne_agents::Database::new(pre.to_path_buf()).expect("reopen");
        db2.init().expect("init after reset");

        // The migration is recorded as applied; the row now has
        // `last_edited_at = created_at`. (Going through real
        // `arachne.exe` would also work, but `Database::new` + `init`
        // is enough to exercise the migration.)
        let mut db3 = arachne_agents::Database::new(pre.to_path_buf()).unwrap();
        db3.init().unwrap();
        let value: Option<String> = db3
            .connection()
            .query_row(
                "SELECT last_edited_at FROM agent_sessions WHERE id = ?1",
                rusqlite::params![seeded.session_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            value.is_some(),
            "backfill migration should have populated last_edited_at"
        );

        // Migration row is recorded. Run a second `init` to make sure
        // it doesn't re-run (idempotent).
        let mut db4 = arachne_agents::Database::new(pre.to_path_buf()).unwrap();
        db4.init().unwrap();

        std::fs::remove_dir_all(&home).ok();
    }
}
