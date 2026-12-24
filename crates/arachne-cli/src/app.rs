//! `ArachneApp` owns the service handles bound to arachne-agents.
//!
//! Mirrors the desktop `AppState` shape, but without Tauri deps. The CLI
//! shares the desktop app's data directory by default; pass a path to
//! `bootstrap` or set `ARACHNE_CLI_HOME` to override.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use arachne_agents::runtime::{AgentRuntime, AskUser};
use arachne_agents::{
    paths, AgentSession, ConversationService, Database, Project, ProjectRepository,
    SessionRepository, SessionService, SnapshotService,
};

/// Cloned-out handle passed to every subcommand handler.
pub struct ArachneApp {
    /// Effective data directory after applying `ARACHNE_CLI_HOME`.
    pub data_dir: PathBuf,
    /// Effective config directory after applying `ARACHNE_CLI_HOME`.
    pub config_dir: PathBuf,
    /// SQLite-backed database wrapper. Borrow `.connection()` for raw rusqlite.
    pub db: Arc<Database>,
    pub session_service: Arc<SessionService>,
    pub conversation_service: Arc<ConversationService>,
    pub snapshot_service: Arc<SnapshotService>,
}

impl ArachneApp {
    /// Build the CLI service bundle. Resolves data/config dirs from
    /// `arachne_agents::paths::app_dirs()`, then layers `ARACHNE_CLI_HOME`
    /// (or the explicit override) on top: the override is treated as
    /// the new data-dir root, with `config/` as a sibling under it.
    pub fn bootstrap(override_home: Option<&Path>) -> Result<Self> {
        let default_dirs = paths::app_dirs();

        let (config_dir, data_dir) = match override_home {
            Some(home) => {
                let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
                (home.join("config"), home)
            }
            None => (default_dirs.config_dir, default_dirs.data_dir),
        };

        std::fs::create_dir_all(&data_dir)
            .with_context(|| format!("creating data dir {}", data_dir.display()))?;
        std::fs::create_dir_all(&config_dir)
            .with_context(|| format!("creating config dir {}", config_dir.display()))?;

        let db_path = data_dir.join("arachne.sqlite");
        let db = Database::new(db_path.clone())
            .with_context(|| format!("opening database at {}", db_path.display()))?;
        db.init()
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("initializing database at {}", db_path.display()))?;
        let db = Arc::new(db);

        let session_service = SessionService::new(db_path.clone());
        let conversation_service =
            ConversationService::new_with_db(data_dir.join("conversations"), db_path);
        let snapshot_dir = data_dir.join("snapshots");
        std::fs::create_dir_all(&snapshot_dir)
            .with_context(|| format!("creating snapshot dir {}", snapshot_dir.display()))?;
        let snapshot_service = SnapshotService::new(snapshot_dir);

        Ok(Self {
            data_dir,
            config_dir,
            db,
            session_service,
            conversation_service,
            snapshot_service,
        })
    }

    /// Runs agents on this data directory.
    pub fn runtime(&self, ask: AskUser) -> Arc<AgentRuntime> {
        AgentRuntime::new(
            self.config_dir.clone(),
            &self.data_dir,
            Arc::clone(&self.session_service),
            Arc::clone(&self.conversation_service),
            ask,
        )
    }

    /// The project of a folder. The first session in a folder registers it.
    pub fn project_for(&self, directory: &Path) -> Result<Project> {
        let folder = directory
            .canonicalize()
            .with_context(|| format!("no such folder: {}", directory.display()))?;
        let known = self.list_projects()?.into_iter().find(|project| {
            Path::new(&project.path)
                .canonicalize()
                .is_ok_and(|path| path == folder)
        });
        if let Some(project) = known {
            return Ok(project);
        }
        let path = folder.to_string_lossy();
        let project = Project {
            id: uuid::Uuid::new_v4().to_string(),
            // Windows marks resolved paths in a way most programs do not read.
            path: path.strip_prefix(r"\\?\").unwrap_or(&path).to_string(),
            name: folder
                .file_name()
                .map_or_else(|| "project".into(), |name| name.to_string_lossy().into_owned()),
            tech_stack: Vec::new(),
            created_at: chrono::Utc::now(),
        };
        ProjectRepository::insert(&self.db, &project)
            .map_err(|error| anyhow::anyhow!("registering the folder: {error}"))?;
        Ok(project)
    }

    /// Convenience: list every project currently in the database.
    pub fn list_projects(&self) -> Result<Vec<Project>> {
        let projects = ProjectRepository::list(&self.db)
            .map_err(|e| anyhow::anyhow!("listing projects: {e}"))?;
        Ok(projects)
    }

    /// Convenience: list every session in the database.
    pub fn list_sessions(&self) -> Result<Vec<AgentSession>> {
        let sessions = SessionRepository::list(&self.db)
            .map_err(|e| anyhow::anyhow!("listing sessions: {e}"))?;
        Ok(sessions)
    }

    /// Convenience: list sessions for one project.
    pub fn sessions_for_project(&self, project_id: &str) -> Result<Vec<AgentSession>> {
        let sessions = SessionRepository::find_by_project(&self.db, project_id)
            .map_err(|e| anyhow::anyhow!("listing sessions for {project_id}: {e}"))?;
        Ok(sessions)
    }

    /// Convenience: list the most-recently-touched sessions first. Used by
    /// `arachne session ls --sort recent`.
    pub fn sessions_recent(&self, limit: i64) -> Result<Vec<AgentSession>> {
        let sessions = SessionRepository::list_recent(&self.db, limit)
            .map_err(|e| anyhow::anyhow!("listing recent sessions: {e}"))?;
        Ok(sessions)
    }
}
