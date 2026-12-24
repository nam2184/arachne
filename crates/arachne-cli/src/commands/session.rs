//! `arachne session …` verbs.
//!
//! Read-only verbs (`ls`, `show`, `messages`, `diff`) run on the shared
//! `arachne-agents::SessionService` + `ConversationService`. `msg` and
//! `stream` run the agent through `arachne-agents::runtime`.

use anyhow::Result;
use clap::Subcommand;

use crate::app::ArachneApp;
use crate::commands::chat::{model_choice, new_session, stop_file, Driver, Mode};
use crate::output::{self, print_json_line, table, OutputFormat};
use arachne_agents::runtime::TurnEnd;

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// List sessions known to the database.
    Ls(SessionLs),
    /// Show one session (metadata + last N messages).
    Show(SessionShow),
    /// Start a session in a folder and print its id.
    New(SessionNew),
    /// Send a message and print the final assistant response.
    Msg(SessionMsg),
    /// Stream a message as NDJSON events on stdout.
    Stream(SessionStream),
    /// Stop an answer that another `arachne` is working on.
    Stop(SessionStop),
    /// Copy a session, so that it can go on in two directions.
    Fork(SessionFork),
    /// Delete a session, transcript, snapshots, and managed worktree.
    Delete(SessionDelete),
    /// Switch the session's provider/model.
    Provider(SessionProvider),
    /// Dump a session's full transcript as NDJSON.
    Messages(SessionMessages),
    /// Show file diffs for a session.
    Diff(SessionDiff),
}

// ---------- ls ----------

/// `arachne session ls --sort {recent,created,title}` ordering.
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
#[clap(rename_all = "lower")]
pub enum SessionLsSort {
    /// Most-recently-touched first (uses `agent_sessions.last_edited_at`).
    /// Default.
    Recent,
    /// Oldest first by `created_at` (then `created_at DESC` so newer is at top).
    Created,
    /// Alphabetical by `title` (fallback to id when title is empty).
    Title,
}

#[derive(Debug, clap::Args)]
pub struct SessionLs {
    /// Filter to one project id.
    #[arg(long)]
    project: Option<String>,
    /// Sort order. Default: recent (most-recently-touched first).
    #[arg(long, value_enum, default_value_t = SessionLsSort::Recent)]
    sort: SessionLsSort,
    /// Limit rows.
    #[arg(long, default_value_t = 50)]
    limit: usize,
}

fn run_ls(app: &mut ArachneApp, args: SessionLs, format: OutputFormat) -> Result<()> {
    // `recent` and `created` both go through the SQL helper that already
    // returns rows in the requested order (so we don't pay an in-Rust
    // sort over the whole table just to chop the limit off).
    let mut sessions: Vec<_> = match args.sort {
        SessionLsSort::Recent => {
            // When `--project` is set with `recent`, fall back to the
            // project-filtered list + in-Rust sort. SQL has no
            // `recent WHERE project_id = ?` helper today; not worth a
            // 2nd method for one verb.
            let fetched = match args.project.as_deref() {
                Some(project_id) => app.sessions_for_project(project_id)?,
                None => app.sessions_recent(args.limit as i64)?,
            };
            if args.project.is_some() {
                let mut sorted = fetched;
                sorted.sort_by(|a, b| {
                    let av = a.last_edited_at.unwrap_or(a.created_at);
                    let bv = b.last_edited_at.unwrap_or(b.created_at);
                    bv.cmp(&av)
                });
                sorted
            } else {
                fetched
            }
        }
        SessionLsSort::Created => match args.project.as_deref() {
            Some(project_id) => {
                let mut s = app.sessions_for_project(project_id)?;
                s.sort_by_key(|sess| sess.created_at);
                s
            }
            None => {
                let mut s = app.list_sessions()?;
                s.sort_by_key(|sess| sess.created_at);
                s
            }
        },
        SessionLsSort::Title => {
            let fetched = match args.project.as_deref() {
                Some(project_id) => app.sessions_for_project(project_id)?,
                None => app.list_sessions()?,
            };
            let mut sorted = fetched;
            sorted.sort_by(|a, b| {
                let a_key = a.title.clone().unwrap_or_else(|| a.id.clone());
                let b_key = b.title.clone().unwrap_or_else(|| b.id.clone());
                a_key.cmp(&b_key)
            });
            sorted
        }
    };

    // The unfiltered recent query is already limited in SQL. Truncating here
    // also covers the project-filtered recent path and the in-memory sorts.
    sessions.truncate(args.limit);

    let rows: Vec<Vec<String>> = sessions
        .into_iter()
        .map(|s| {
            let last_edited = s
                .last_edited_at
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_else(|| "-".into());
            vec![
                s.id,
                s.project_id,
                s.provider,
                s.model,
                s.parent_session_id.unwrap_or_else(|| "-".into()),
                s.created_at.to_rfc3339(),
                last_edited,
                s.title.unwrap_or_default(),
            ]
        })
        .collect();

    match format {
        OutputFormat::Json => output::print(format, &rows)?,
        _ => output::print_str(&table(
            &[
                "ID",
                "PROJECT",
                "PROVIDER",
                "MODEL",
                "PARENT",
                "CREATED",
                "LAST EDITED",
                "TITLE",
            ],
            rows,
        )),
    }
    Ok(())
}

#[derive(Debug, clap::Args)]
pub struct SessionShow {
    /// Session id to display.
    session_id: String,
    /// Number of trailing messages to render.
    #[arg(long, default_value_t = 10)]
    last: usize,
}

fn run_show(app: &mut ArachneApp, args: SessionShow, format: OutputFormat) -> Result<()> {
    let session = app
        .session_service
        .get_session(&args.session_id)
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("session not found: {}", args.session_id))?;

    let messages = app
        .conversation_service
        .read_ui_conversation(&args.session_id)
        .map_err(anyhow::Error::msg)?
        .messages;
    let tail: Vec<_> = messages.iter().rev().take(args.last).collect();

    match format {
        OutputFormat::Json => {
            output::print(
                format,
                &serde_json::json!({
                    "session": session,
                    "tail": tail,
                }),
            )?;
        }
        _ => {
            output::print_str(&format!(
                "session: {} ({})\n",
                session.id,
                session.title.unwrap_or_default()
            ));
            output::print_str(&format!(
                "project: {}  provider: {}  model: {}\n",
                session.project_id, session.provider, session.model
            ));
            output::print_str(&format!("messages (last {}):\n", tail.len()));
            for m in tail.iter().rev() {
                output::print_str(&format!("  [{}] {}\n", m.role, m.content));
            }
        }
    }
    Ok(())
}

// ---------- messages ----------

#[derive(Debug, clap::Args)]
pub struct SessionMessages {
    session_id: String,
    /// Skip the first N messages (for paging).
    #[arg(long, default_value_t = 0)]
    from: usize,
    /// Take only N messages after `--from`.
    #[arg(long)]
    take: Option<usize>,
}

fn run_messages(app: &mut ArachneApp, args: SessionMessages) -> Result<()> {
    require_session(app, &args.session_id)?;
    let messages = app
        .conversation_service
        .read_ui_conversation(&args.session_id)
        .map_err(anyhow::Error::msg)?
        .messages;
    let slice = messages
        .into_iter()
        .skip(args.from)
        .take(args.take.unwrap_or(usize::MAX));

    for message in slice {
        print_json_line(&message)?;
    }
    Ok(())
}

// ---------- diff ----------

#[derive(Debug, clap::Args)]
pub struct SessionDiff {
    session_id: String,
}

fn run_diff(app: &mut ArachneApp, args: SessionDiff) -> Result<()> {
    require_session(app, &args.session_id)?;
    // Get the diff for the most recent turn. Pass None to mean "all/last turn".
    let diffs = app
        .conversation_service
        .get_session_diff(&args.session_id, None)
        .map_err(anyhow::Error::msg)?;
    output::print(OutputFormat::Json, &diffs)?;
    Ok(())
}

// ---------- provider switch ----------

#[derive(Debug, clap::Args)]
pub struct SessionProvider {
    session_id: String,
    provider: String,
    model: String,
}

fn run_provider(app: &mut ArachneApp, args: SessionProvider, format: OutputFormat) -> Result<()> {
    require_session(app, &args.session_id)?;
    app.session_service
        .update_session_provider(&args.session_id, &args.provider, &args.model)
        .map_err(anyhow::Error::msg)?;
    match format {
        OutputFormat::Json => output::print(
            format,
            &serde_json::json!({
                "session_id": args.session_id,
                "provider": args.provider,
                "model": args.model,
            }),
        )?,
        _ => println!(
            "switched {} to {} / {}",
            args.session_id, args.provider, args.model
        ),
    }
    Ok(())
}

// ---------- delete ----------

#[derive(Debug, clap::Args)]
pub struct SessionDelete {
    session_id: String,
}

fn run_delete(app: &mut ArachneApp, args: SessionDelete, format: OutputFormat) -> Result<()> {
    require_session(app, &args.session_id)?;
    let deleted = app
        .session_service
        .delete_session_tree(&args.session_id)
        .map_err(anyhow::Error::msg)?;
    let cleanup_warnings = deleted.cleanup_errors;
    match format {
        OutputFormat::Json => output::print(
            format,
            &serde_json::json!({
                "deleted_session_ids": deleted
                    .sessions
                    .iter()
                    .map(|session| &session.id)
                    .collect::<Vec<_>>(),
                "cleanup_warnings": cleanup_warnings,
            }),
        )?,
        _ => {
            println!("deleted session {}", args.session_id);
            for warning in cleanup_warnings {
                eprintln!("warning: {warning}");
            }
        }
    }
    Ok(())
}

fn require_session(app: &ArachneApp, session_id: &str) -> Result<()> {
    if app
        .session_service
        .get_session(session_id)
        .map_err(anyhow::Error::msg)?
        .is_none()
    {
        anyhow::bail!("session not found: {session_id}");
    }
    Ok(())
}

// ---------- new ----------

#[derive(Debug, clap::Args)]
pub struct SessionNew {
    /// The folder to work in.
    #[arg(long, default_value = ".")]
    dir: std::path::PathBuf,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
    /// Work on a copy of the git repository, as the desktop app does.
    #[arg(long)]
    worktree: bool,
}

fn run_new(app: &mut ArachneApp, args: SessionNew, format: OutputFormat) -> Result<()> {
    let (provider, model) = model_choice(app, args.provider, args.model)?;
    let id = new_session(app, &args.dir, provider, model, args.worktree)?;
    match format {
        OutputFormat::Json => output::print(format, &serde_json::json!({ "session_id": id }))?,
        _ => println!("{id}"),
    }
    Ok(())
}

// ---------- msg, stream ----------

fn choose_model(
    app: &ArachneApp,
    session_id: &str,
    provider: Option<String>,
    model: Option<String>,
) -> Result<()> {
    let session = app
        .session_service
        .get_session(session_id)
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("session not found: {session_id}"))?;
    if provider.is_none() && model.is_none() {
        return Ok(());
    }
    let provider = provider.or(Some(session.provider));
    let (provider, model) = model_choice(app, provider, model)?;
    app.session_service
        .update_session_provider(session_id, &provider, &model)
        .map_err(anyhow::Error::msg)
}

#[derive(Debug, clap::Args)]
pub struct SessionMsg {
    session_id: String,
    message: String,
    #[arg(long, value_enum, default_value_t = Mode::Ask)]
    mode: Mode,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
}
fn run_msg(app: &mut ArachneApp, args: SessionMsg, format: OutputFormat) -> Result<()> {
    choose_model(app, &args.session_id, args.provider, args.model)?;
    let mut driver = Driver::new(app)?;
    let end = driver.turn(
        &args.session_id,
        args.message,
        args.mode,
        std::sync::Arc::new(|_| {}),
    )?;
    let (answer, stopped) = match end {
        TurnEnd::Answered(answer) => (answer, false),
        TurnEnd::Stopped => (String::new(), true),
    };
    match format {
        OutputFormat::Json => output::print(
            format,
            &serde_json::json!({
                "session_id": args.session_id,
                "answer": answer,
                "stopped": stopped,
            }),
        )?,
        _ if stopped => eprintln!("stopped"),
        _ => println!("{answer}"),
    }
    Ok(())
}

#[derive(Debug, clap::Args)]
pub struct SessionStream {
    session_id: String,
    message: String,
    #[arg(long, value_enum, default_value_t = Mode::Ask)]
    mode: Mode,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
}
fn run_stream(app: &mut ArachneApp, args: SessionStream) -> Result<()> {
    choose_model(app, &args.session_id, args.provider, args.model)?;
    let mut driver = Driver::new(app)?;
    let events = std::sync::Arc::new(|event| {
        let _ = print_json_line(&event);
    });
    let end = driver.turn(&args.session_id, args.message, args.mode, events)?;
    print_json_line(&serde_json::json!({
        "type": "end",
        "session_id": args.session_id,
        "stopped": end == TurnEnd::Stopped,
    }))
}

#[derive(Debug, clap::Args)]
pub struct SessionStop {
    session_id: String,
}
fn run_stop(app: &mut ArachneApp, args: SessionStop) -> Result<()> {
    require_session(app, &args.session_id)?;
    let is_idle = || app.session_service.acquire_run(&args.session_id).is_ok();
    if is_idle() {
        println!("not running");
        return Ok(());
    }
    let file = stop_file(app, &args.session_id);
    std::fs::create_dir_all(file.parent().expect("the stop file has a folder"))?;
    std::fs::write(&file, "")?;
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if is_idle() {
            println!("stopped");
            return Ok(());
        }
    }
    let _ = std::fs::remove_file(file);
    anyhow::bail!("the session is still running; if the desktop app runs it, stop it there")
}

#[derive(Debug, clap::Args)]
pub struct SessionFork {
    session_id: String,
    /// Copy only the messages up to this one, counted from 1.
    #[arg(long)]
    from_msg: Option<usize>,
}
fn run_fork(app: &mut ArachneApp, args: SessionFork, format: OutputFormat) -> Result<()> {
    let session = app
        .session_service
        .get_session(&args.session_id)
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("session not found: {}", args.session_id))?;
    let id = new_session(
        app,
        std::path::Path::new(&session.source_directory),
        session.provider,
        session.model,
        session.directory != session.source_directory,
    )?;
    app.conversation_service
        .copy_conversation(&args.session_id, &id, args.from_msg)
        .map_err(anyhow::Error::msg)?;
    if let Some(title) = &session.title {
        app.session_service
            .update_session_title(&id, Some(&format!("{title} (copy)")))
            .map_err(anyhow::Error::msg)?;
    }
    match format {
        OutputFormat::Json => output::print(format, &serde_json::json!({ "session_id": id }))?,
        _ => println!("{id}"),
    }
    Ok(())
}

// ---------- dispatcher ----------

pub fn dispatch(
    cmd: SessionCommand,
    app: &mut ArachneApp,
    global_output: OutputFormat,
) -> Result<()> {
    match cmd {
        SessionCommand::Ls(a) => run_ls(app, a, global_output),
        SessionCommand::Show(a) => run_show(app, a, global_output),
        SessionCommand::Messages(a) => run_messages(app, a),
        SessionCommand::Diff(a) => run_diff(app, a),
        SessionCommand::Provider(a) => run_provider(app, a, global_output),
        SessionCommand::Delete(a) => run_delete(app, a, global_output),
        SessionCommand::New(a) => run_new(app, a, global_output),
        SessionCommand::Msg(a) => run_msg(app, a, global_output),
        SessionCommand::Stream(a) => run_stream(app, a),
        SessionCommand::Stop(a) => run_stop(app, a),
        SessionCommand::Fork(a) => run_fork(app, a, global_output),
    }
}

// ---------- tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ArachneApp;

    fn fresh_app() -> ArachneApp {
        let home = std::env::temp_dir().join(format!("arachne-cli-test-{}", uuid::Uuid::new_v4()));
        ArachneApp::bootstrap(Some(&home)).expect("bootstrap")
    }

    fn parse(args: &[&str]) -> crate::Command {
        crate::parse_command_from(args)
    }
    fn run(cmd: crate::Command, app: &mut crate::ArachneApp) -> anyhow::Result<()> {
        crate::dispatch_command(cmd, app, OutputFormat::Json)
    }

    #[test]
    fn ls_on_empty_db_returns_no_rows() {
        let mut app = fresh_app();
        let cmd: crate::Command = parse(&["arachne", "session", "ls"]);
        run(cmd, &mut app).unwrap();
        let list = app.list_sessions().unwrap();
        assert!(list.is_empty());
    }

    #[test]
    fn show_unknown_session_returns_error() {
        let mut app = fresh_app();
        let cmd: crate::Command = parse(&["arachne", "session", "show", "fake-id"]);
        let result = run(cmd, &mut app);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("session not found"));
    }

    #[test]
    fn provider_unknown_session_returns_error() {
        let mut app = fresh_app();
        let cmd: crate::Command = parse(&[
            "arachne",
            "session",
            "provider",
            "fake-id",
            "anthropic",
            "claude",
        ]);
        let result = run(cmd, &mut app);
        assert!(result.is_err());
    }

    #[test]
    fn msg_to_an_unknown_session_returns_error() {
        let mut app = fresh_app();
        let cmd: crate::Command = parse(&["arachne", "session", "msg", "anything", "hi"]);
        let error = run(cmd, &mut app).unwrap_err();
        assert!(error.to_string().contains("session not found"));
    }
}
