//! `arachne project …` verbs.

use anyhow::{Context, Result};
use chrono::Utc;
use clap::Subcommand;

use crate::app::ArachneApp;
use crate::output::{self, table, OutputFormat};
use arachne_agents::{Project, ProjectRepository};

#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// List known projects.
    Ls(ProjectLs),
    /// Print the active project (selected via `.arachne/current-project`
    /// in the cwd, or the most-recently-registered one).
    Current(ProjectCurrent),
    /// Register a project at `<path>`.
    Add(ProjectAdd),
    /// Switch the active project.
    #[command(name = "use")]
    Use(ProjectUse),
    /// Unregister a project (does not touch the filesystem).
    Remove(ProjectRemove),
}

// ---------- ls ----------

#[derive(Debug, clap::Args)]
pub struct ProjectLs {}

fn run_ls(app: &mut ArachneApp, _args: ProjectLs, format: OutputFormat) -> Result<()> {
    let projects = app.list_projects()?;
    let rows: Vec<Vec<String>> = projects
        .iter()
        .map(|p: &Project| {
            vec![
                p.id.clone(),
                p.name.clone(),
                p.path.clone(),
                p.created_at.to_rfc3339(),
            ]
        })
        .collect();

    match format {
        OutputFormat::Json => output::print(format, &projects)?,
        _ => output::print_str(&table(&["ID", "NAME", "DIRECTORY", "CREATED"], rows)),
    }
    Ok(())
}

// ---------- current ----------

#[derive(Debug, clap::Args)]
pub struct ProjectCurrent {}

fn run_current(app: &mut ArachneApp, _args: ProjectCurrent, format: OutputFormat) -> Result<()> {
    let marker = std::env::current_dir()?.join(".arachne/current-project");
    let marker_id = std::fs::read_to_string(&marker)
        .ok()
        .map(|s| s.trim().to_string());

    let projects = app.list_projects()?;
    let chosen = marker_id
        .as_deref()
        .and_then(|id| projects.iter().find(|p| p.id == id))
        .or_else(|| {
            projects
                .iter()
                .max_by(|a, b| a.created_at.cmp(&b.created_at))
        });

    match chosen {
        Some(p) => match format {
            OutputFormat::Json => output::print(format, &p)?,
            _ => {
                output::print_str(&format!("{}\t{}\t{}\n", p.id, p.name, p.path));
            }
        },
        None => {
            eprintln!("no project is currently set (run `arachne project add <path>` first)");
        }
    }
    Ok(())
}

// ---------- add ----------

#[derive(Debug, clap::Args)]
pub struct ProjectAdd {
    path: std::path::PathBuf,
    #[arg(long)]
    name: Option<String>,
    /// Detect the project tech stack before registering.
    ///
    /// **Wired only on the desktop app today**; logged and skipped in v1.
    #[arg(long)]
    stack_detect: bool,
}

fn run_add(app: &mut ArachneApp, args: ProjectAdd, format: OutputFormat) -> Result<()> {
    let path = args.path.canonicalize().unwrap_or(args.path.clone());
    if !path.is_dir() {
        anyhow::bail!("not a directory: {}", path.display());
    }
    let id = uuid::Uuid::new_v4().to_string();
    let name = args.name.unwrap_or_else(|| {
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("project")
            .to_string()
    });

    let project = Project {
        id: id.clone(),
        path: path.to_string_lossy().into_owned(),
        name,
        tech_stack: Vec::new(),
        created_at: Utc::now(),
    };

    let conn = &app.db;
    ProjectRepository::insert(conn, &project)
        .map_err(|e| anyhow::anyhow!("inserting new project: {e}"))?;

    if args.stack_detect {
        tracing::info!(
            "stack detection requested but stack detector is wired in the desktop app today; skipped in v1"
        );
    }
    match format {
        OutputFormat::Json => output::print(format, &project)?,
        _ => println!("added project {id} -> {}", path.display()),
    }
    Ok(())
}

// ---------- use ----------

#[derive(Debug, clap::Args)]
pub struct ProjectUse {
    /// Project id (or unique name) to make current.
    project: String,
}

fn run_use(app: &mut ArachneApp, args: ProjectUse, format: OutputFormat) -> Result<()> {
    let projects = app.list_projects()?;
    let id = projects
        .iter()
        .find(|p| p.id == args.project || p.name == args.project)
        .map(|p| p.id.clone())
        .ok_or_else(|| anyhow::anyhow!("project not found: {}", args.project))?;

    let cwd = std::env::current_dir()?;
    let marker_dir = cwd.join(".arachne");
    std::fs::create_dir_all(&marker_dir)
        .with_context(|| format!("creating {}", marker_dir.display()))?;
    std::fs::write(marker_dir.join("current-project"), &id)
        .with_context(|| format!("writing current-project for {id}"))?;

    match format {
        OutputFormat::Json => output::print(format, &serde_json::json!({ "project_id": id }))?,
        _ => println!("current project: {id}"),
    }
    Ok(())
}

// ---------- remove ----------

#[derive(Debug, clap::Args)]
pub struct ProjectRemove {
    /// Project id or unique name to remove.
    project: String,
    /// Keep the on-disk snapshot rows (delete only the project row).
    #[arg(long)]
    keep_snapshot: bool,
}

fn run_remove(app: &mut ArachneApp, args: ProjectRemove, format: OutputFormat) -> Result<()> {
    let projects = app.list_projects()?;
    let target = projects
        .iter()
        .find(|p| p.id == args.project || p.name == args.project)
        .ok_or_else(|| anyhow::anyhow!("project not found: {}", args.project))?
        .id
        .clone();

    let conn = &app.db;
    ProjectRepository::delete(conn, &target)
        .map_err(|e| anyhow::anyhow!("deleting project: {e}"))?;
    let mut cleanup_warnings = Vec::new();
    if !args.keep_snapshot {
        let snapshots = app.snapshot_service.base_dir().join(&target);
        if snapshots.exists() {
            if let Err(error) = std::fs::remove_dir_all(&snapshots) {
                cleanup_warnings.push(format!(
                    "failed to delete snapshots at {}: {error}",
                    snapshots.display()
                ));
            }
        }
    }
    match format {
        OutputFormat::Json => output::print(
            format,
            &serde_json::json!({
                "project_id": target,
                "snapshots_kept": args.keep_snapshot,
                "cleanup_warnings": cleanup_warnings,
            }),
        )?,
        _ => {
            println!("removed project {target}");
            for warning in cleanup_warnings {
                eprintln!("warning: {warning}");
            }
        }
    }
    Ok(())
}

// ---------- dispatcher ----------

pub fn dispatch(
    cmd: ProjectCommand,
    app: &mut ArachneApp,
    global_output: OutputFormat,
) -> Result<()> {
    match cmd {
        ProjectCommand::Ls(a) => run_ls(app, a, global_output),
        ProjectCommand::Current(a) => run_current(app, a, global_output),
        ProjectCommand::Add(a) => run_add(app, a, global_output),
        ProjectCommand::Use(a) => run_use(app, a, global_output),
        ProjectCommand::Remove(a) => run_remove(app, a, global_output),
    }
}

// ---------- tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ArachneApp;

    /// Fresh `ArachneApp` rooted in a unique tempdir. Caller should
    /// `best-effort cleanup` after; tests don't share state.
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
    fn add_then_ls_round_trip() {
        let mut app = fresh_app();
        let scratch = std::env::temp_dir().join(format!("scratch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&scratch).unwrap();

        let cmd: crate::Command = parse(&["arachne", "project", "add", scratch.to_str().unwrap()]);
        run(cmd, &mut app).unwrap();

        let projects = app.list_projects().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(
            projects[0].name,
            scratch.file_name().unwrap().to_str().unwrap()
        );

        std::fs::remove_dir_all(&scratch).ok();
    }

    #[test]
    fn use_then_current_then_remove() {
        let mut app = fresh_app();
        let scratch = std::env::temp_dir().join(format!("scratch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&scratch).unwrap();

        let cmd: crate::Command = parse(&[
            "arachne",
            "project",
            "add",
            scratch.to_str().unwrap(),
            "--name",
            "scratchproj",
        ]);
        run(cmd, &mut app).unwrap();

        let cwd_original = std::env::current_dir().unwrap();
        std::env::set_current_dir(&scratch).unwrap();
        let cmd: crate::Command = parse(&["arachne", "project", "use", "scratchproj"]);
        run(cmd, &mut app).unwrap();
        let marker = std::fs::read_to_string(scratch.join(".arachne/current-project")).unwrap();
        let marker = marker.trim().to_string();
        assert!(!marker.is_empty(), "use should have written a project id");

        let cmd: crate::Command = parse(&["arachne", "project", "current"]);
        run(cmd, &mut app).unwrap();

        std::env::set_current_dir(&cwd_original).unwrap();

        let cmd: crate::Command = parse(&["arachne", "project", "remove", "scratchproj"]);
        run(cmd, &mut app).unwrap();
        assert!(app.list_projects().unwrap().is_empty());

        std::fs::remove_dir_all(&scratch).ok();
    }

    #[test]
    fn remove_unknown_project_returns_error() {
        let mut app = fresh_app();
        let cmd: crate::Command = parse(&["arachne", "project", "remove", "does-not-exist"]);
        let result = run(cmd, &mut app);
        assert!(result.is_err(), "remove on unknown id should error");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("project not found"));
    }
}
