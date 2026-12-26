use std::path::PathBuf;
use std::sync::Arc;

use crate::database::{
    Database, ProjectRepository, SessionGroupRepository, SessionRepository, SubagentRepository,
};
use crate::sandbox::path::strip_verbatim_prefix;
use crate::{
    is_subagent_id, AgentSession, ConversationService, SessionGroup, SnapshotService, Subagent,
    SubagentKind, SubagentState, WorktreeService, SUBAGENT_PREFIX,
};

#[derive(Debug)]
pub struct CreatedSessionChat {
    pub root_session_id: String,
    pub chat_session_id: String,
    pub created_root_session_id: Option<String>,
    converted_session: Option<AgentSession>,
    lifecycle_guards: Vec<SessionRunGuard>,
}

/// Canonicalize session directories at the DB boundary so UI display,
/// prompts, tool cwd, and sandbox roots use one path identity.
pub(crate) fn canonicalize_directory(input: &str) -> PathBuf {
    let raw = PathBuf::from(input);
    let canonical = raw.canonicalize().unwrap_or_else(|_| raw.clone());
    strip_verbatim_prefix(canonical)
}

pub struct SessionService {
    db_path: PathBuf,
    data_dir: PathBuf,
    worktree_service: Arc<WorktreeService>,
    run_lock_dir: PathBuf,
}

#[derive(Debug)]
pub struct SessionRunGuard {
    _file: std::fs::File,
}

#[derive(Debug)]
pub struct DeletedSessions {
    pub sessions: Vec<AgentSession>,
    pub cleanup_errors: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingSessionCleanup {
    sessions: Vec<AgentSession>,
}

impl SessionService {
    pub fn new(db_path: PathBuf) -> Arc<Self> {
        let worktree_dir = db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("worktrees");
        let data_dir = db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .to_path_buf();
        let run_lock_dir = db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("run-locks");
        let service = Arc::new(Self {
            db_path,
            data_dir,
            worktree_service: WorktreeService::new(worktree_dir),
            run_lock_dir,
        });
        if let Err(error) = service.db() {
            tracing::warn!("Failed to initialize session database: {}", error);
        }
        service.retry_pending_cleanup();
        service
    }

    pub fn create_session(
        &self,
        project_id: String,
        directory: String,
        provider: String,
        model: String,
    ) -> Result<String, String> {
        self.create_session_with_parent(project_id, directory, provider, model, None)
            .map(|(id, _created)| id)
    }

    pub fn create_top_level_session(
        &self,
        project_id: String,
        directory: String,
        provider: String,
        model: String,
    ) -> Result<(String, bool), String> {
        let db = self.db()?;
        if ProjectRepository::find_by_id(&db, &project_id)?.is_none() {
            return Err("Project must exist before creating sessions".to_string());
        }

        let raw_path = PathBuf::from(&directory);
        if !raw_path.exists() || !raw_path.is_dir() {
            return Err(format!("Session directory does not exist: {directory}"));
        }

        let canonical = canonicalize_directory(&directory)
            .to_string_lossy()
            .to_string();
        if let Some(existing) =
            SessionRepository::find_top_level_by_project_directory(&db, &project_id, &canonical)?
        {
            return Ok((existing.id, false));
        }

        self.create_session_with_parent(project_id, directory, provider, model, None)
    }

    /// Same as `create_session`, but the agent works in the directory itself
    /// and never in a worktree. For front ends that show the user that folder.
    pub fn create_session_in_place(
        &self,
        project_id: String,
        directory: &str,
        provider: String,
        model: String,
    ) -> Result<String, String> {
        let db = self.db()?;
        if ProjectRepository::find_by_id(&db, &project_id)?.is_none() {
            return Err("Project must exist before creating sessions".to_string());
        }
        let canonical = canonicalize_directory(directory);
        if !canonical.is_dir() {
            return Err(format!("Session directory does not exist: {directory}"));
        }
        let directory = canonical.to_string_lossy().to_string();
        let session = AgentSession::new(project_id, directory, provider, model);
        SessionRepository::insert(&db, &session)?;
        Ok(session.id)
    }

    /// Same as `create_session` but with an optional `parent_session_id` for
    /// sub-agents. When `parent.is_some()` the directory is allowed to differ
    /// from the caller's but it still must exist.
    pub fn create_session_with_parent(
        &self,
        project_id: String,
        directory: String,
        provider: String,
        model: String,
        parent: Option<String>,
    ) -> Result<(String, bool), String> {
        let db = self.db()?;
        if ProjectRepository::find_by_id(&db, &project_id)?.is_none() {
            return Err("Project must exist before creating sessions".to_string());
        }

        let _parent_guard = if let Some(parent_id) = parent.as_deref() {
            let (parent_session, guard) = self.lock_session_root(parent_id)?;
            if parent_session.parent_session_id.is_some() {
                return Err(
                    "persistent session chats can only be created under a root session".to_string(),
                );
            }
            Some(guard)
        } else {
            None
        };

        // Validate the raw input first so the error preserves the user's path.
        let raw_path = PathBuf::from(&directory);
        if !raw_path.exists() || !raw_path.is_dir() {
            return Err(format!("Session directory does not exist: {directory}"));
        }

        let canonical = canonicalize_directory(&directory)
            .to_string_lossy()
            .to_string();

        let mut session = AgentSession::new(project_id, canonical, provider, model);
        session.parent_session_id = parent;
        self.provision_session_worktree(&mut session)?;
        let id = session.id.clone();
        if let Err(error) = SessionRepository::insert(&db, &session) {
            let cleanup = self.cleanup_unpersisted_session(&session);
            return if cleanup.is_empty() {
                Err(error)
            } else {
                Err(format!("{error}; cleanup: {}", cleanup.join("; ")))
            };
        }
        if session.parent_session_id.is_none() {
            if let Err(error) = self.refresh_session_summary(&id) {
                tracing::warn!(session_id = %id, error = %error, "failed to generate routing summary");
            }
        }
        Ok((id, true))
    }

    pub fn root_session_id(&self, session_id: &str) -> Result<String, String> {
        let mut session = self
            .get_session(session_id)?
            .ok_or_else(|| format!("session not found: {session_id}"))?;
        if is_subagent_id(session_id) {
            // Its parent may be a chat below a root.
            if let Some(parent) = &session.parent_session_id {
                session = self
                    .get_session(parent)?
                    .ok_or_else(|| format!("session not found: {parent}"))?;
            }
        }
        Ok(session.parent_session_id.unwrap_or(session.id))
    }

    /// Makes the session of a subagent. One that may change files gets a
    /// worktree, which has what `parent` has now, committed or not. Without git
    /// it works in the parent's folder, which `background` does not allow.
    pub fn create_subagent(
        &self,
        parent: &AgentSession,
        description: &str,
        kind: SubagentKind,
        background: bool,
    ) -> Result<AgentSession, String> {
        let mut session = AgentSession::child_of(
            parent,
            parent.directory.clone(),
            parent.provider.clone(),
            parent.model.clone(),
        );
        session.id = format!("{SUBAGENT_PREFIX}{}", session.id);
        session.title = Some(description.to_string());
        session.source_directory = parent.directory.clone();
        if kind == SubagentKind::General {
            let worktree = self.worktree_service.provision_subagent(
                &session.project_id,
                &session.id,
                std::path::Path::new(&parent.directory),
            )?;
            match worktree {
                Some(worktree) => {
                    session.source_directory =
                        worktree.source_directory.to_string_lossy().to_string();
                    session.directory = worktree.directory.to_string_lossy().to_string();
                }
                None if background => {
                    return Err("this folder is not a git repository with a commit, so a \
                                subagent that changes files would work in the same files as \
                                you. Start it without `background`, or as `explore`"
                        .to_string())
                }
                None => {}
            }
        }
        let subagent = Subagent {
            id: session.id.clone(),
            parent_id: parent.id.clone(),
            description: description.to_string(),
            kind,
            state: SubagentState::Queued,
            result: String::new(),
            run: 1,
        };
        if let Err(error) = SubagentRepository::insert(&self.db()?, &session, &subagent) {
            let cleanup = self.cleanup_unpersisted_session(&session);
            return Err([vec![error], cleanup].concat().join("; "));
        }
        Ok(session)
    }

    /// The subagents that the agent of a session started, oldest first.
    pub fn subagents(&self, parent_id: &str) -> Result<Vec<Subagent>, String> {
        SubagentRepository::of_parent(&self.db()?, parent_id)
    }

    pub fn subagent(&self, id: &str) -> Result<Option<Subagent>, String> {
        SubagentRepository::find(&self.db()?, id)
    }

    /// The subagents that ended and whose result the agent of `parent_id` has
    /// not seen.
    pub fn unreported_subagents(&self, parent_id: &str) -> Result<Vec<Subagent>, String> {
        SubagentRepository::unreported(&self.db()?, parent_id)
    }

    pub fn mark_subagent_reported(&self, subagent: &Subagent) -> Result<(), String> {
        SubagentRepository::mark_reported(&self.db()?, &subagent.id, subagent.run)
    }

    pub fn begin_subagent_run(&self, id: &str) -> Result<(), String> {
        SubagentRepository::begin_run(&self.db()?, id)
    }

    pub fn set_subagent_running(&self, id: &str) -> Result<(), String> {
        SubagentRepository::set_running(&self.db()?, id)
    }

    pub fn finish_subagent(
        &self,
        id: &str,
        state: SubagentState,
        result: &str,
        is_reported: bool,
    ) -> Result<(), String> {
        SubagentRepository::finish(&self.db()?, id, state, result, is_reported)
    }

    /// Finds the subagents whose process ended while they ran. A running one
    /// holds its run lock, in this process or another.
    pub fn settle_subagents(&self, parent_id: &str) -> Result<(), String> {
        let db = self.db()?;
        for subagent in SubagentRepository::of_parent(&db, parent_id)? {
            if subagent.state.is_over() {
                continue;
            }
            let Ok(_run) = self.acquire_run(&subagent.id) else {
                continue;
            };
            // It may have ended between the list and the lock.
            let current = SubagentRepository::find(&db, &subagent.id)?;
            if current.is_some_and(|current| !current.state.is_over()) {
                let state = SubagentState::Interrupted;
                SubagentRepository::finish(&db, &subagent.id, state, "", false)?;
            }
        }
        Ok(())
    }

    pub fn worktrees(&self) -> &WorktreeService {
        &self.worktree_service
    }

    /// The chats of a root session, without its subagents.
    fn chats_of(db: &Database, root_id: &str) -> Result<Vec<AgentSession>, String> {
        let mut chats = SessionRepository::children_of(db, root_id)?;
        chats.retain(|chat| !is_subagent_id(&chat.id));
        Ok(chats)
    }

    pub fn root_session(&self, session_id: &str) -> Result<AgentSession, String> {
        let root_id = self.root_session_id(session_id)?;
        self.get_session(&root_id)?
            .ok_or_else(|| format!("root session not found: {root_id}"))
    }

    pub fn session_chats(&self, root_session_id: &str) -> Result<Vec<AgentSession>, String> {
        let db = self.db()?;
        let root = SessionRepository::find_by_id(&db, root_session_id)?
            .ok_or_else(|| format!("root session not found: {root_session_id}"))?;
        if root.parent_session_id.is_some() {
            return Err("session_chats requires a root session id".to_string());
        }
        Self::chats_of(&db, root_session_id)
    }

    pub fn create_session_chat(&self, session_id: &str) -> Result<CreatedSessionChat, String> {
        if is_subagent_id(session_id) {
            return Err("a subagent has no chats of its own".to_string());
        }
        let db = self.db()?;
        let (session, root_guard) = self.lock_session_root(session_id)?;
        let mut _lifecycle_guards = vec![root_guard];

        let (root, converted_session, chat_count, converted_title) =
            if let Some(parent_id) = session.parent_session_id.as_deref() {
                let root = SessionRepository::find_by_id(&db, parent_id)?
                    .ok_or_else(|| format!("root session not found: {parent_id}"))?;
                if root.parent_session_id.is_some() {
                    return Err("persistent chats cannot be nested below another chat".to_string());
                }
                let chat_count = Self::chats_of(&db, &root.id)?.len();
                (root, None, chat_count, None)
            } else {
                let existing_chats = Self::chats_of(&db, &session.id)?;
                if existing_chats.is_empty() {
                    let mut new_root = AgentSession::new(
                        session.project_id.clone(),
                        session.source_directory.clone(),
                        session.provider.clone(),
                        session.model.clone(),
                    );
                    new_root.summary_json = session.summary_json.clone();
                    _lifecycle_guards.push(self.acquire_run(&new_root.id)?);
                    let converted_title = if session
                        .title
                        .as_deref()
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
                    {
                        Some(default_chat_title(1))
                    } else {
                        session.title.clone()
                    };
                    (new_root, Some(session.clone()), 1, converted_title)
                } else {
                    let chat_count = existing_chats.len();
                    (session.clone(), None, chat_count, None)
                }
            };

        let mut chat = AgentSession::child_of(
            &root,
            root.source_directory.clone(),
            root.provider.clone(),
            root.model.clone(),
        );
        chat.title = Some(default_chat_title(chat_count + 1));
        self.provision_session_worktree(&mut chat)?;
        match self.acquire_run(&chat.id) {
            Ok(guard) => _lifecycle_guards.push(guard),
            Err(error) => {
                let cleanup = self.cleanup_unpersisted_session(&chat);
                return if cleanup.is_empty() {
                    Err(error)
                } else {
                    Err(format!("{error}; cleanup: {}", cleanup.join("; ")))
                };
            }
        }
        let persist_result = if let Some(original) = converted_session.as_ref() {
            SessionRepository::convert_to_root_with_chat(
                &db,
                original,
                &root,
                &chat,
                converted_title.as_deref(),
            )
        } else {
            SessionRepository::insert(&db, &chat)
        };
        if let Err(error) = persist_result {
            let cleanup = self.cleanup_unpersisted_session(&chat);
            return if cleanup.is_empty() {
                Err(error)
            } else {
                Err(format!("{error}; cleanup: {}", cleanup.join("; ")))
            };
        }
        let chat_id = chat.id.clone();
        let root_id = root.id.clone();

        Ok(CreatedSessionChat {
            root_session_id: root_id.clone(),
            chat_session_id: chat_id,
            created_root_session_id: converted_session
                .as_ref()
                .map(|_| root_id),
            converted_session,
            lifecycle_guards: _lifecycle_guards,
        })
    }

    pub fn rollback_session_chat_creation(
        &self,
        created: CreatedSessionChat,
    ) -> Result<(), String> {
        let CreatedSessionChat {
            root_session_id,
            chat_session_id,
            converted_session,
            lifecycle_guards,
            ..
        } = created;
        let _lifecycle_guards = lifecycle_guards;
        let db = self.db()?;
        let chat = SessionRepository::find_by_id(&db, &chat_session_id)?;
        let root = if converted_session.is_some() {
            SessionRepository::find_by_id(&db, &root_session_id)?
        } else {
            None
        };
        let cleanup_sessions = [chat, root].into_iter().flatten().collect::<Vec<_>>();
        let cleanup_record = self.write_pending_cleanup(&chat_session_id, &cleanup_sessions)?;
        SessionRepository::rollback_chat_creation(
            &db,
            &chat_session_id,
            converted_session.as_ref(),
            &root_session_id,
        )?;
        let errors = self.finish_pending_cleanup(&cleanup_record, &cleanup_sessions);
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        Ok(())
    }

    fn lock_session_root(
        &self,
        session_id: &str,
    ) -> Result<(AgentSession, SessionRunGuard), String> {
        loop {
            let db = self.db()?;
            let initial = SessionRepository::find_by_id(&db, session_id)?
                .ok_or_else(|| format!("session not found: {session_id}"))?;
            let root_id = initial
                .parent_session_id
                .as_deref()
                .unwrap_or(&initial.id)
                .to_string();
            let guard = self.acquire_run(&root_id)?;
            let current = SessionRepository::find_by_id(&db, session_id)?
                .ok_or_else(|| format!("session not found: {session_id}"))?;
            let current_root_id = current
                .parent_session_id
                .as_deref()
                .unwrap_or(&current.id);
            if current_root_id == root_id {
                return Ok((current, guard));
            }
        }
    }

    pub fn get_session(&self, id: &str) -> Result<Option<AgentSession>, String> {
        SessionRepository::find_by_id(&self.db()?, id)
    }

    pub fn get_all_sessions(&self) -> Result<Vec<AgentSession>, String> {
        SessionRepository::list(&self.db()?)
    }

    pub fn sessions_in_group(&self, group_id: &str) -> Result<Vec<AgentSession>, String> {
        let groups = self.get_all_groups()?;
        let Some(group) = groups.into_iter().find(|group| group.id == group_id) else {
            return Ok(Vec::new());
        };
        let mut sessions = Vec::new();
        for session_id in group.session_ids {
            let root_id = self.root_session_id(&session_id).unwrap_or(session_id);
            if let Some(session) = self.get_session(&root_id)? {
                sessions.push(session);
            }
        }
        Ok(sessions)
    }

    pub fn delete_session(&self, id: &str) -> Result<(), String> {
        let deleted = self.delete_session_tree(id)?;
        if deleted.cleanup_errors.is_empty() {
            Ok(())
        } else {
            Err(deleted.cleanup_errors.join("; "))
        }
    }

    pub fn delete_session_tree(&self, id: &str) -> Result<DeletedSessions, String> {
        let primary_guard = self.acquire_run(id)?;
        let db = self.db()?;
        let Some(session) = SessionRepository::find_by_id(&db, id)? else {
            return Ok(DeletedSessions {
                sessions: Vec::new(),
                cleanup_errors: Vec::new(),
            });
        };

        // The chats of a root and the subagents of both. A subagent's worktree
        // belongs to its parent's folder, so it goes first.
        let mut sessions = Vec::new();
        for child in SessionRepository::children_of(&db, id)? {
            sessions.extend(SessionRepository::children_of(&db, &child.id)?);
            sessions.push(child);
        }
        let mut child_ids =
            sessions.iter().map(|session| session.id.as_str()).collect::<Vec<_>>();
        child_ids.sort_unstable();
        let child_guards = child_ids
            .into_iter()
            .map(|session_id| self.acquire_run(session_id))
            .collect::<Result<Vec<_>, _>>()?;
        sessions.push(session);
        let _run_guards = (primary_guard, child_guards);

        let ids = sessions
            .iter()
            .map(|session| session.id.clone())
            .collect::<Vec<_>>();
        let cleanup_record = self.write_pending_cleanup(id, &sessions)?;
        if let Err(error) = SessionRepository::delete_many(&db, &ids) {
            let _ = std::fs::remove_file(&cleanup_record);
            return Err(error);
        }

        let cleanup_errors = self.finish_pending_cleanup(&cleanup_record, &sessions);
        Ok(DeletedSessions {
            sessions,
            cleanup_errors,
        })
    }

    pub fn acquire_run(&self, session_id: &str) -> Result<SessionRunGuard, String> {
        if session_id.is_empty()
            || !session_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(format!("invalid session id for run lock: {session_id}"));
        }
        std::fs::create_dir_all(&self.run_lock_dir).map_err(|error| error.to_string())?;
        let path = self.run_lock_dir.join(format!("{session_id}.lock"));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .map_err(|error| error.to_string())?;
        fs2::FileExt::try_lock_exclusive(&file)
            .map_err(|_| format!("session already has an active run: {session_id}"))?;
        Ok(SessionRunGuard { _file: file })
    }

    fn cleanup_session_artifacts(&self, session: &AgentSession) -> Vec<String> {
        let mut errors = Vec::new();
        if let Err(error) = self.worktree_service.remove(session) {
            errors.push(format!("failed to remove worktree: {error}"));
        }
        let conversations = ConversationService::new(self.data_dir.join("conversations"));
        if let Err(error) = conversations.delete_conversation(&session.id) {
            errors.push(format!("failed to delete conversation files: {error}"));
        }
        let snapshots = SnapshotService::new(self.data_dir.join("snapshots"));
        if let Err(error) = snapshots.delete_session(session) {
            errors.push(format!("failed to delete snapshot files: {error}"));
        }
        errors
    }

    fn cleanup_unpersisted_session(&self, session: &AgentSession) -> Vec<String> {
        match self.write_pending_cleanup(&session.id, std::slice::from_ref(session)) {
            Ok(path) => self.finish_pending_cleanup(&path, std::slice::from_ref(session)),
            Err(error) => {
                let mut errors = vec![format!("failed to journal cleanup: {error}")];
                errors.extend(self.cleanup_session_artifacts(session));
                errors
            }
        }
    }

    fn cleanup_dir(&self) -> PathBuf {
        self.data_dir.join("pending-cleanup")
    }

    fn write_pending_cleanup(
        &self,
        record_id: &str,
        sessions: &[AgentSession],
    ) -> Result<PathBuf, String> {
        let directory = self.cleanup_dir();
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        let payload = serde_json::to_vec_pretty(&PendingSessionCleanup {
            sessions: sessions.to_vec(),
        })
        .map_err(|error| error.to_string())?;
        let path = directory.join(format!("{record_id}.json"));
        let temporary = directory.join(format!(".{record_id}.{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&temporary, payload).map_err(|error| error.to_string())?;
        if path.exists() {
            std::fs::remove_file(&path).map_err(|error| {
                let _ = std::fs::remove_file(&temporary);
                error.to_string()
            })?;
        }
        std::fs::rename(&temporary, &path).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            error.to_string()
        })?;
        Ok(path)
    }

    fn finish_pending_cleanup(
        &self,
        record_path: &std::path::Path,
        sessions: &[AgentSession],
    ) -> Vec<String> {
        let mut errors = sessions
            .iter()
            .flat_map(|session| {
                self.cleanup_session_artifacts(session)
                    .into_iter()
                    .map(move |error| format!("session {}: {error}", session.id))
            })
            .collect::<Vec<_>>();
        if errors.is_empty() {
            if let Err(error) = std::fs::remove_file(record_path) {
                errors.push(format!("failed to clear cleanup record: {error}"));
            }
        }
        errors
    }

    fn retry_pending_cleanup(&self) {
        let directory = self.cleanup_dir();
        let Ok(entries) = std::fs::read_dir(&directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let record = std::fs::read(&path)
                .map_err(|error| error.to_string())
                .and_then(|bytes| {
                    serde_json::from_slice::<PendingSessionCleanup>(&bytes)
                        .map_err(|error| error.to_string())
                });
            let Ok(record) = record else {
                tracing::warn!(path = %path.display(), "failed to read pending session cleanup");
                continue;
            };
            let mut session_ids = record
                .sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>();
            session_ids.sort_unstable();
            session_ids.dedup();
            let Ok(_guards) = session_ids
                .into_iter()
                .map(|session_id| self.acquire_run(session_id))
                .collect::<Result<Vec<_>, _>>()
            else {
                continue;
            };
            let db = match self.db() {
                Ok(db) => db,
                Err(error) => {
                    tracing::warn!(path = %path.display(), error = %error, "failed to check pending session cleanup");
                    continue;
                }
            };
            let mut lookup_failed = false;
            let still_active = record.sessions.iter().any(|session| {
                match SessionRepository::find_by_id(&db, &session.id) {
                    Ok(found) => found.is_some(),
                    Err(_) => {
                        lookup_failed = true;
                        true
                    }
                }
            });
            if lookup_failed {
                tracing::warn!(path = %path.display(), "failed to verify pending session cleanup");
                continue;
            }
            if still_active {
                if let Err(error) = std::fs::remove_file(&path) {
                    tracing::warn!(path = %path.display(), error = %error, "failed to discard inactive cleanup intent");
                }
                continue;
            }
            for error in self.finish_pending_cleanup(&path, &record.sessions) {
                tracing::warn!(path = %path.display(), error = %error, "pending session cleanup remains incomplete");
            }
        }
    }

    pub fn create_group(&self, session_ids: Vec<String>) -> Result<String, String> {
        let db = self.db()?;
        let root_ids = self.normalize_session_ids_to_roots(session_ids)?;
        let group = SessionGroup::new(root_ids);
        let id = group.id.clone();
        SessionGroupRepository::insert(&db, &group)?;
        Ok(id)
    }

    pub fn get_all_groups(&self) -> Result<Vec<SessionGroup>, String> {
        SessionGroupRepository::list(&self.db()?)
    }

    pub fn delete_group(&self, id: &str) -> Result<(), String> {
        SessionGroupRepository::delete(&self.db()?, id)
    }

    pub fn rename_group(&self, id: &str, name: Option<String>) -> Result<(), String> {
        SessionGroupRepository::rename(&self.db()?, id, name)
    }

    pub fn add_session_to_group(&self, session_id: &str, group_id: &str) -> Result<(), String> {
        let root_id = self.root_session_id(session_id)?;
        SessionGroupRepository::add_session(&self.db()?, group_id, &root_id)
    }

    pub fn remove_session_from_group(&self, session_id: &str) -> Result<(), String> {
        let root_id = self.root_session_id(session_id)?;
        SessionGroupRepository::remove_session(&self.db()?, &root_id)
    }

    pub fn update_session_provider(
        &self,
        session_id: &str,
        provider: &str,
        model: &str,
    ) -> Result<(), String> {
        SessionRepository::update_provider(&self.db()?, session_id, provider, model)
    }

    pub fn update_session_summary(
        &self,
        session_id: &str,
        summary_json: Option<&str>,
    ) -> Result<(), String> {
        SessionRepository::update_summary(&self.db()?, session_id, summary_json)
    }

    pub fn update_session_title(
        &self,
        session_id: &str,
        title: Option<&str>,
    ) -> Result<(), String> {
        if self.get_session(session_id)?.is_none() {
            return Err(format!("session not found: {session_id}"));
        }
        SessionRepository::update_title(&self.db()?, session_id, title)
    }

    pub fn touch_session(&self, session_id: &str) -> Result<(), String> {
        SessionRepository::touch(&self.db()?, session_id)
    }

    pub fn refresh_session_summary(&self, session_id: &str) -> Result<(), String> {
        let session = self
            .get_session(session_id)?
            .ok_or_else(|| format!("session not found: {session_id}"))?;
        let summary = crate::routing::DiscoveryDispatcher::default()
            .discover(std::path::Path::new(&session.directory));
        let json = serde_json::to_string(&summary).map_err(|e| e.to_string())?;
        self.update_session_summary(session_id, Some(&json))
    }

    fn db(&self) -> Result<Database, String> {
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }

        let db = Database::new(self.db_path.clone()).map_err(|e| e.to_string())?;
        db.init()?;
        Ok(db)
    }

    fn provision_session_worktree(&self, session: &mut AgentSession) -> Result<(), String> {
        let source = PathBuf::from(&session.source_directory);
        let Some(worktree) =
            self.worktree_service
                .provision(&session.project_id, &session.id, &source)?
        else {
            return Ok(());
        };
        session.source_directory = worktree.source_directory.to_string_lossy().to_string();
        session.directory = worktree.directory.to_string_lossy().to_string();
        Ok(())
    }

    fn normalize_session_ids_to_roots(
        &self,
        session_ids: Vec<String>,
    ) -> Result<Vec<String>, String> {
        let mut roots = Vec::new();
        for session_id in session_ids {
            let root_id = self.root_session_id(&session_id)?;
            if !roots.contains(&root_id) {
                roots.push(root_id);
            }
        }
        Ok(roots)
    }
}

fn default_chat_title(number: usize) -> String {
    format!("Chat {number}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{MessageRepository, ProjectRepository};
    use crate::{Message, MessageRole, Project};
    use chrono::Utc;
    use tempfile::TempDir;

    fn git(work: &std::path::Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(work)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repository(work: &std::path::Path) {
        git(work, &["init"]);
        git(work, &["config", "user.email", "test@example.com"]);
        git(work, &["config", "user.name", "Arachne Test"]);
        std::fs::write(work.join("tracked.txt"), "committed\n").unwrap();
        git(work, &["add", "."]);
        git(work, &["commit", "-m", "initial"]);
    }

    /// Builds a session service backed by a temp file, and returns the
    /// session working directory (also a temp dir) used to satisfy the
    /// `directory must exist` validation in `create_session`.
    fn make_service() -> (Arc<SessionService>, TempDir, TempDir) {
        let work_dir = TempDir::new().expect("tempdir for sessions");
        let db_dir = TempDir::new().expect("tempdir for db");
        let db_path = db_dir.path().join("sessions.sqlite");
        let service = SessionService::new(db_path);
        // Trigger eager initialization so init errors surface here.
        let _ = service.db();
        (service, work_dir, db_dir)
    }

    fn seed_project(service: &SessionService, id: &str, name: &str) {
        let db = service.db().expect("db");
        let project = Project {
            id: id.to_string(),
            path: format!("/tmp/{id}"),
            name: name.to_string(),
            tech_stack: vec![],
            created_at: Utc::now(),
        };
        ProjectRepository::insert(&db, &project).expect("insert project");
    }

    fn log(label: &str, message: &str) {
        println!("[session test] {} -> {}", label, message);
    }

    #[test]
    fn create_session_requires_existing_project() {
        let (service, work, _db) = make_service();
        let result = service.create_session(
            "missing-project".to_string(),
            work.path().to_string_lossy().to_string(),
            "anthropic".to_string(),
            "claude-sonnet-4-20250514".to_string(),
        );
        log(
            "create_session_requires_existing_project",
            &format!("{:?}", result),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Project must exist"));
    }

    #[test]
    fn create_session_requires_existing_directory() {
        let (service, _work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let result = service.create_session(
            "p1".to_string(),
            "/path/that/does/not/exist".to_string(),
            "anthropic".to_string(),
            "claude-sonnet-4-20250514".to_string(),
        );
        log(
            "create_session_requires_existing_directory",
            &format!("{:?}", result),
        );
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("Session directory does not exist"));
    }

    #[test]
    fn create_session_persists_and_returns_id() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .expect("create_session");

        log(
            "create_session_persists_and_returns_id",
            &format!("id={}", id),
        );
        assert!(!id.is_empty());

        let session = service
            .get_session(&id)
            .expect("get_session")
            .expect("found");
        assert_eq!(session.id, id);
        assert_eq!(session.project_id, "p1");
        assert_eq!(session.provider, "anthropic");
        assert_eq!(session.model, "claude-sonnet-4-20250514");
        assert_eq!(
            session.directory,
            canonicalize_directory(&work.path().to_string_lossy())
                .to_string_lossy()
                .to_string()
        );
    }

    #[test]
    fn get_all_sessions_lists_them() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let other = tempfile::tempdir().unwrap();
        let id_a = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        let id_b = service
            .create_session(
                "p1".to_string(),
                other.path().to_string_lossy().to_string(),
                "openai".to_string(),
                "gpt-4.1".to_string(),
            )
            .unwrap();

        let sessions = service.get_all_sessions().expect("get_all_sessions");
        log(
            "get_all_sessions_lists_them",
            &format!("{} sessions", sessions.len()),
        );
        assert_eq!(sessions.len(), 2);
        let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&id_a.as_str()));
        assert!(ids.contains(&id_b.as_str()));
    }

    #[test]
    fn create_session_allows_same_project_directory() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let id_a = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        let id_b = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "openai".to_string(),
                "gpt-4.1".to_string(),
            )
            .unwrap();

        let sessions = service.get_all_sessions().expect("get_all_sessions");
        assert_ne!(id_a, id_b);
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn create_top_level_session_reuses_same_project_directory() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let (id_a, created_a) = service
            .create_top_level_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        let (id_b, created_b) = service
            .create_top_level_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "openai".to_string(),
                "gpt-4.1".to_string(),
            )
            .unwrap();

        let sessions = service.get_all_sessions().expect("get_all_sessions");
        assert!(created_a);
        assert!(!created_b);
        assert_eq!(id_a, id_b);
        assert_eq!(sessions.len(), 1);
    }

    #[test]
    fn git_sessions_receive_isolated_worktrees_with_dirty_state() {
        let (service, work, _db) = make_service();
        init_repository(work.path());
        std::fs::write(work.path().join("tracked.txt"), "dirty\n").unwrap();
        std::fs::write(work.path().join("untracked.txt"), "new\n").unwrap();
        seed_project(&service, "p1", "arachne");

        let first_id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude".to_string(),
            )
            .unwrap();
        let second_id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude".to_string(),
            )
            .unwrap();
        let first = service.get_session(&first_id).unwrap().unwrap();
        let second = service.get_session(&second_id).unwrap().unwrap();

        assert_eq!(first.source_directory, second.source_directory);
        assert_ne!(first.directory, second.directory);
        assert_eq!(
            std::fs::read_to_string(PathBuf::from(&first.directory).join("tracked.txt")).unwrap(),
            "dirty\n"
        );
        assert_eq!(
            std::fs::read_to_string(PathBuf::from(&first.directory).join("untracked.txt")).unwrap(),
            "new\n"
        );
        std::fs::write(
            PathBuf::from(&first.directory).join("tracked.txt"),
            "first\n",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(PathBuf::from(&second.directory).join("tracked.txt")).unwrap(),
            "dirty\n"
        );

        service.delete_session(&first_id).unwrap();
        assert!(!PathBuf::from(first.directory).exists());
    }

    #[test]
    fn create_session_chat_converts_root_and_transfers_group() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let root_id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        let group_id = service.create_group(vec![root_id.clone()]).unwrap();

        let created = service.create_session_chat(&root_id).unwrap();

        assert_ne!(created.root_session_id, root_id);
        assert_ne!(created.chat_session_id, root_id);
        let old_root = service.get_session(&root_id).unwrap().unwrap();
        let new_chat = service
            .get_session(&created.chat_session_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            old_root.parent_session_id.as_deref(),
            Some(created.root_session_id.as_str())
        );
        assert_eq!(
            new_chat.parent_session_id.as_deref(),
            Some(created.root_session_id.as_str())
        );
        assert_eq!(old_root.title.as_deref(), Some("Chat 1"));
        assert_eq!(new_chat.title.as_deref(), Some("Chat 2"));
        assert_eq!(old_root.group_id.as_deref(), Some(group_id.as_str()));
        assert_eq!(new_chat.group_id.as_deref(), Some(group_id.as_str()));

        let groups = service.get_all_groups().unwrap();
        let group = groups.iter().find(|group| group.id == group_id).unwrap();
        assert_eq!(group.session_ids, vec![created.root_session_id.clone()]);
    }

    #[test]
    fn create_session_chat_from_child_creates_sibling_under_root() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let root_id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        let first = service.create_session_chat(&root_id).unwrap();
        let first_root_id = first.root_session_id.clone();
        let first_chat_id = first.chat_session_id.clone();
        drop(first);
        let second = service.create_session_chat(&first_chat_id).unwrap();

        assert_eq!(second.root_session_id, first_root_id);
        let chats = service.session_chats(&first_root_id).unwrap();
        assert_eq!(chats.len(), 3);
        assert!(chats
            .iter()
            .all(|chat| chat.parent_session_id.as_deref() == Some(first_root_id.as_str())));
        assert_eq!(chats[0].title.as_deref(), Some("Chat 1"));
        assert_eq!(chats[1].title.as_deref(), Some("Chat 2"));
        assert_eq!(chats[2].title.as_deref(), Some("Chat 3"));
    }

    #[test]
    fn rollback_chat_creation_restores_original_root() {
        let (service, work, _db) = make_service();
        init_repository(work.path());
        seed_project(&service, "p1", "arachne");
        let original_id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude".to_string(),
            )
            .unwrap();
        let created = service.create_session_chat(&original_id).unwrap();
        let chat = service
            .get_session(&created.chat_session_id)
            .unwrap()
            .unwrap();
        let root_id = created.root_session_id.clone();
        let chat_id = created.chat_session_id.clone();

        service.rollback_session_chat_creation(created).unwrap();

        let original = service.get_session(&original_id).unwrap().unwrap();
        assert!(original.parent_session_id.is_none());
        assert!(original.title.is_none());
        assert!(service
            .get_session(&root_id)
            .unwrap()
            .is_none());
        assert!(service
            .get_session(&chat_id)
            .unwrap()
            .is_none());
        assert!(!PathBuf::from(chat.directory).exists());
    }

    #[test]
    fn root_run_lock_serializes_chat_creation() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let root_id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude".to_string(),
            )
            .unwrap();
        let guard = service.acquire_run(&root_id).unwrap();

        let error = service.create_session_chat(&root_id).unwrap_err();
        assert!(error.contains("active run"));
        assert!(service.session_chats(&root_id).unwrap().is_empty());

        drop(guard);
        service.create_session_chat(&root_id).unwrap();
    }

    #[test]
    fn delete_session_removes_from_db() {
        let (service, work, db_dir) = make_service();
        seed_project(&service, "p1", "arachne");
        let id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        let db = Database::new(db_dir.path().join("sessions.sqlite")).unwrap();
        db.init().unwrap();
        MessageRepository::insert(
            &db,
            &Message::new(id.clone(), MessageRole::User, "legacy".to_string()),
        )
        .unwrap();

        service.delete_session(&id).expect("delete_session");
        let found = service.get_session(&id).expect("get_session");
        log(
            "delete_session_removes_from_db",
            &format!("found={:?}", found),
        );
        assert!(found.is_none());
    }

    #[test]
    fn active_run_prevents_session_deletion() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude".to_string(),
            )
            .unwrap();
        let guard = service.acquire_run(&id).unwrap();

        let error = service.delete_session(&id).unwrap_err();
        assert!(error.contains("active run"));
        assert!(service.get_session(&id).unwrap().is_some());

        drop(guard);
        service.delete_session(&id).unwrap();
        assert!(service.get_session(&id).unwrap().is_none());
    }

    #[test]
    fn pending_cleanup_is_retried_on_startup() {
        let (service, work, db_dir) = make_service();
        let session = AgentSession::new(
            "p1".to_string(),
            work.path().to_string_lossy().to_string(),
            "anthropic".to_string(),
            "claude".to_string(),
        );
        let conversations = ConversationService::new(db_dir.path().join("conversations"));
        let said = || conversations.get_messages(&session.id).unwrap().len();
        conversations.append_message(&session.id, crate::MessageRole::User, "hi".into()).unwrap();
        let snapshot = db_dir
            .path()
            .join("snapshots")
            .join(&session.project_id)
            .join(&session.id)
            .join("HEAD");
        std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        std::fs::write(&snapshot, "snapshot").unwrap();
        let record = service
            .write_pending_cleanup(&session.id, std::slice::from_ref(&session))
            .unwrap();
        assert!(record.exists());

        let guard = service.acquire_run(&session.id).unwrap();
        service.retry_pending_cleanup();
        assert!(record.exists());
        assert!(snapshot.exists());
        assert_eq!(said(), 1);

        drop(guard);
        service.retry_pending_cleanup();

        assert!(!record.exists());
        assert!(!snapshot.exists());
        assert_eq!(said(), 0);
    }

    #[test]
    fn active_child_prevents_root_tree_deletion() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let original_id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude".to_string(),
            )
            .unwrap();
        let created = service.create_session_chat(&original_id).unwrap();
        let root_id = created.root_session_id.clone();
        let chat_id = created.chat_session_id.clone();
        drop(created);
        let guard = service.acquire_run(&chat_id).unwrap();

        let error = service.delete_session_tree(&root_id).unwrap_err();
        assert!(error.contains("active run"));
        assert!(service
            .get_session(&root_id)
            .unwrap()
            .is_some());
        assert!(service.get_session(&original_id).unwrap().is_some());
        assert!(service
            .get_session(&chat_id)
            .unwrap()
            .is_some());

        drop(guard);
        service.delete_session_tree(&root_id).unwrap();
        assert!(service.get_session(&original_id).unwrap().is_none());
        assert!(service
            .get_session(&chat_id)
            .unwrap()
            .is_none());
    }

    #[test]
    fn create_group_persists_with_session_links() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let other = tempfile::tempdir().unwrap();
        let id_a = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        let id_b = service
            .create_session(
                "p1".to_string(),
                other.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();

        let group_id = service
            .create_group(vec![id_a.clone(), id_b.clone()])
            .expect("create_group");
        let groups = service.get_all_groups().expect("get_all_groups");
        log(
            "create_group_persists_with_session_links",
            &format!("{} groups", groups.len()),
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, group_id);
        assert_eq!(groups[0].session_ids.len(), 2);

        // Sessions now report their group_id.
        let sa = service.get_session(&id_a).unwrap().unwrap();
        let sb = service.get_session(&id_b).unwrap().unwrap();
        assert_eq!(sa.group_id.as_deref(), Some(group_id.as_str()));
        assert_eq!(sb.group_id.as_deref(), Some(group_id.as_str()));
    }

    #[test]
    fn update_session_provider_changes_fields() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        service
            .update_session_provider(&id, "openai", "gpt-4.1")
            .expect("update_session_provider");
        let s = service.get_session(&id).unwrap().unwrap();
        log(
            "update_session_provider_changes_fields",
            &format!("{}/{}", s.provider, s.model),
        );
        assert_eq!(s.provider, "openai");
        assert_eq!(s.model, "gpt-4.1");
    }

    #[test]
    fn rename_group_updates_name() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        let group_id = service.create_group(vec![id]).expect("create_group");

        service
            .rename_group(&group_id, Some("Plan A".to_string()))
            .expect("rename_group");
        let groups = service.get_all_groups().expect("get_all_groups");
        log(
            "rename_group_updates_name",
            &format!("{:?}", groups[0].name),
        );
        assert_eq!(groups[0].name.as_deref(), Some("Plan A"));

        service
            .rename_group(&group_id, None)
            .expect("rename_group to none");
        let groups = service.get_all_groups().expect("get_all_groups");
        assert!(groups[0].name.is_none());
    }

    #[test]
    fn add_session_to_group_links_correctly() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let other = tempfile::tempdir().unwrap();
        let id_a = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        let id_b = service
            .create_session(
                "p1".to_string(),
                other.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();

        let g1 = service
            .create_group(vec![id_a.clone()])
            .expect("create_group");
        // Add id_b to the same group.
        service
            .add_session_to_group(&id_b, &g1)
            .expect("add_session_to_group");
        let groups = service.get_all_groups().expect("get_all_groups");
        log(
            "add_session_to_group_links_correctly",
            &format!("{:?}", groups[0].session_ids),
        );
        assert_eq!(groups[0].session_ids.len(), 2);
        assert!(groups[0].session_ids.contains(&id_a));
        assert!(groups[0].session_ids.contains(&id_b));
    }

    #[test]
    fn remove_session_from_group_unlinks() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let other = tempfile::tempdir().unwrap();
        let id_a = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();
        let id_b = service
            .create_session(
                "p1".to_string(),
                other.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();

        let g = service
            .create_group(vec![id_a.clone(), id_b.clone()])
            .expect("create_group");
        service
            .remove_session_from_group(&id_a)
            .expect("remove_session_from_group");
        let groups = service.get_all_groups().expect("get_all_groups");
        log(
            "remove_session_from_group_unlinks",
            &format!("{:?}", groups[0].session_ids),
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].session_ids, vec![id_b.clone()]);
    }

    #[test]
    fn get_session_returns_none_for_unknown_id() {
        let (service, _work, _db) = make_service();
        let found = service.get_session("does-not-exist").expect("get_session");
        log(
            "get_session_returns_none_for_unknown_id",
            &format!("{:?}", found),
        );
        assert!(found.is_none());
    }

    #[test]
    fn multiple_services_can_share_db() {
        // Demonstrates the multi-connection capability with the temp file.
        let (svc_a, work, db_dir) = make_service();
        seed_project(&svc_a, "p1", "arachne");
        let id = svc_a
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();

        // A second service opened on the same file should see the same session.
        let db_path = db_dir.path().join("sessions.sqlite");
        let svc_b = SessionService::new(db_path);
        let s = svc_b.get_session(&id).unwrap().expect("found via svc_b");
        log(
            "multiple_services_can_share_db",
            &format!("id={} provider={}", s.id, s.provider),
        );
        assert_eq!(s.id, id);
        assert_eq!(s.provider, "anthropic");
    }

    #[test]
    fn directory_must_be_a_directory_not_a_file() {
        // Edge case: path exists but is a file, not a directory.
        let (service, _work, db_dir) = make_service();
        seed_project(&service, "p1", "arachne");

        let file_path = db_dir.path().join("not-a-dir.txt");
        std::fs::write(&file_path, "hello").unwrap();

        let result = service.create_session(
            "p1".to_string(),
            file_path.to_string_lossy().to_string(),
            "anthropic".to_string(),
            "claude-sonnet-4-20250514".to_string(),
        );
        log(
            "directory_must_be_a_directory_not_a_file",
            &format!("{:?}", result),
        );
        assert!(result.is_err());
    }

    #[test]
    fn create_session_with_parent_persists_link() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let parent_id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .unwrap();

        // A different directory for the child (e.g. a subagent worktree).
        let peer_dir = tempfile::tempdir().unwrap();
        let (child_id, child_created) = service
            .create_session_with_parent(
                "p1".to_string(),
                peer_dir.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
                Some(parent_id.clone()),
            )
            .expect("create child");
        assert!(child_created);

        let child = service.get_session(&child_id).unwrap().unwrap();
        log(
            "create_session_with_parent_persists_link",
            &format!("child={} parent={:?}", child.id, child.parent_session_id),
        );
        assert_eq!(child.parent_session_id.as_deref(), Some(parent_id.as_str()));
        assert_eq!(
            child.directory,
            canonicalize_directory(&peer_dir.path().to_string_lossy())
                .to_string_lossy()
                .to_string()
        );
    }

    #[test]
    fn create_session_with_none_parent_keeps_null() {
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");
        let (id, created) = service
            .create_session_with_parent(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
                None,
            )
            .unwrap();
        assert!(created);

        let s = service.get_session(&id).unwrap().unwrap();
        assert!(s.parent_session_id.is_none());
    }

    #[test]
    fn create_session_canonicalizes_directory() {
        // The dialog can return a path with mixed casing or a path
        // that traverses a symlink. The persisted value must be the
        // canonical form so the sandbox, the system prompt, the UI
        // display, and `ToolContext.project_root` all see the same
        // string.
        let (service, work, _db) = make_service();
        seed_project(&service, "p1", "arachne");

        let id = service
            .create_session(
                "p1".to_string(),
                work.path().to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .expect("create_session");

        let session = service.get_session(&id).unwrap().unwrap();
        let expected = canonicalize_directory(&work.path().to_string_lossy());
        let stored = PathBuf::from(&session.directory);

        // Byte-level equality on the canonical form. On POSIX,
        // `canonicalize` returns the same path the tempdir gave us.
        // On Windows it strips the `\\?\` verbatim prefix (handled by
        // canonicalize_directory's `strip_verbatim_prefix` call).
        assert_eq!(stored, expected);
    }

    #[test]
    #[cfg(unix)]
    fn create_session_canonicalizes_through_symlink() {
        // Regression: if the user's chosen directory is reached via a
        // symlink, the persisted value must follow the symlink so the
        // sandbox's project_root matches what `realpath` would return
        // when the sandbox canonicalizes the LLM's tool-call input.
        let (service, work_root, _db) = make_service();
        seed_project(&service, "p1", "arachne");

        let real = work_root.path().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        let link = work_root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let id = service
            .create_session(
                "p1".to_string(),
                link.to_string_lossy().to_string(),
                "anthropic".to_string(),
                "claude-sonnet-4-20250514".to_string(),
            )
            .expect("create_session");

        let session = service.get_session(&id).unwrap().unwrap();
        let stored = PathBuf::from(&session.directory);

        // On POSIX, canonicalize follows the symlink. Windows symlink
        // tests are gated out — the production code path still uses
        // `canonicalize`, which Windows supports natively.
        assert_eq!(stored, real.canonicalize().unwrap());
        assert_ne!(
            stored,
            PathBuf::from(link.to_string_lossy().to_string()),
            "symlink must not be preserved in the persisted directory"
        );
    }
}
