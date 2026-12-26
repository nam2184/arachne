//! What was said in each session, in `conversations.sqlite`: one row per
//! message, so that a save costs the same however long the conversation is.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

use crate::snapshot::SessionFileDiff;
use crate::{Message, MessageRole};

pub struct ConversationService {
    base_dir: PathBuf,
    db_path: Option<PathBuf>,
    /// Opened at the first use.
    connection: Mutex<Option<Connection>>,
    activity_touches: Mutex<HashMap<String, std::time::Instant>>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConversationFile {
    pub session_id: String,
    pub messages: Vec<ConversationMessage>,
    pub summary: Option<String>,
    /// Structured recent-tail messages preserved verbatim across a
    /// compaction. Mirrors opencode's `tail_start_id` / `recent`:
    /// after compaction, the runner replays these as real
    /// conversation messages between the synthetic summary user
    /// message and any post-tail user input. Default `[]` for
    /// sessions that have never been compacted and for older
    /// conversation files written before this field existed; the
    /// runner falls back to the legacy `<recent-context>` system
    /// block when this is empty but `messages` contains one.
    #[serde(default)]
    pub recent_messages: Vec<ConversationMessage>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConversationMessage {
    pub id: String,
    pub role: String,
    pub content: String,
    pub timestamp: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionTurnDiff {
    pub message_id: String,
    /// Post-turn git tree-hash of the worktree. Pairs with the previous turn's
    /// `snapshot_hash` to compute the per-turn diff. Present only when the
    /// snapshot service is enabled for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_hash: Option<String>,
    pub diff: Vec<SessionFileDiff>,
}

/// How the diffs were stored before the database.
#[derive(serde::Deserialize)]
struct SessionDiffFile {
    turns: Vec<SessionTurnDiff>,
}

impl ConversationService {
    pub fn new(base_dir: PathBuf) -> Arc<Self> {
        Self::new_inner(base_dir, None)
    }

    pub fn new_with_db(base_dir: PathBuf, db_path: PathBuf) -> Arc<Self> {
        Self::new_inner(base_dir, Some(db_path))
    }

    fn new_inner(base_dir: PathBuf, db_path: Option<PathBuf>) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&base_dir);
        Arc::new(Self {
            base_dir,
            db_path,
            connection: Mutex::new(None),
            activity_touches: Mutex::new(HashMap::new()),
        })
    }

    /// Starts an empty conversation. One that exists is emptied.
    pub fn create_conversation(&self, session_id: &str) -> Result<(), String> {
        self.write(|tx| {
            remove(tx, session_id)?;
            insert_conversation(tx, session_id, None, &[])
        })
    }

    pub fn append_message(
        &self,
        session_id: &str,
        role: MessageRole,
        content: String,
    ) -> Result<String, String> {
        self.append(session_id, role, content, true)
    }

    /// Adds a message that the user sees and the model does not.
    pub fn append_ui_message(
        &self,
        session_id: &str,
        role: MessageRole,
        content: String,
    ) -> Result<String, String> {
        self.append(session_id, role, content, false)
    }

    /// Adds a message that only the model sees. A second one with the same id
    /// changes nothing.
    pub fn append_model_message(
        &self,
        session_id: &str,
        message_id: &str,
        content: String,
    ) -> Result<(), String> {
        let message = Message::new(session_id.to_string(), MessageRole::User, content);
        let message =
            ConversationMessage { id: message_id.to_string(), ..ConversationMessage::from(message) };
        self.write(|tx| {
            self.open(tx, session_id)?;
            let is_there: bool = tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM messages WHERE session_id = ?1 AND id = ?2)",
                    [session_id, message_id],
                    |row| row.get(0),
                )
                .map_err(text)?;
            if is_there {
                return Ok(());
            }
            insert_message(tx, session_id, &message, true, false)
        })
    }

    fn append(
        &self,
        session_id: &str,
        role: MessageRole,
        content: String,
        for_model: bool,
    ) -> Result<String, String> {
        let message =
            ConversationMessage::from(Message::new(session_id.to_string(), role, content));
        self.write(|tx| {
            self.open(tx, session_id)?;
            insert_message(tx, session_id, &message, for_model, true)
        })?;
        self.touch_session(session_id);
        Ok(message.id)
    }

    /// Persist an assistant message inline during streaming. Unlike
    /// `append_message` (which buffers the whole assistant turn in memory
    /// and writes once at the end), this updates the persisted content
    /// of an existing assistant message in place. If no message with
    /// `message_id` exists yet, a new one is created with the supplied
    /// initial content. Subsequent calls REPLACE the content of that
    /// message (callers compose the full ContentPart JSON before each
    /// write).
    ///
    /// This is what makes the runner crash-resilient: tool calls and
    /// tool results are flushed to disk as they arrive, so an
    /// unexpected process exit leaves a coherent partial message
    /// rather than losing the entire turn.
    pub fn upsert_message_content(
        &self,
        session_id: &str,
        message_id: &str,
        role: MessageRole,
        content: &str,
    ) -> Result<(), String> {
        self.write(|tx| {
            self.open(tx, session_id)?;
            let updated = tx
                .execute(
                    "UPDATE messages SET content = ?3 WHERE session_id = ?1 AND id = ?2",
                    params![session_id, message_id, content],
                )
                .map_err(text)?;
            if updated == 0 {
                let mut message = ConversationMessage::from(Message::new(
                    session_id.to_string(),
                    role,
                    content.to_string(),
                ));
                message.id = message_id.to_string();
                return insert_message(tx, session_id, &message, true, true);
            }
            // A compaction since the last save took it from the model's side.
            tx.execute(
                "UPDATE messages SET ai_seq = (
                     SELECT COALESCE(MAX(ai_seq), 0) + 1 FROM messages WHERE session_id = ?1
                 ) WHERE session_id = ?1 AND id = ?2 AND ai_seq IS NULL",
                params![session_id, message_id],
            )
            .map_err(text)?;
            Ok(())
        })?;
        self.touch_session(session_id);
        Ok(())
    }

    /// What the model sees.
    pub fn read_ai_conversation(&self, session_id: &str) -> Result<ConversationFile, String> {
        self.read(session_id, |db| {
            let (summary, recent): (Option<String>, String) = db
                .query_row(
                    "SELECT summary, recent FROM conversations WHERE session_id = ?1",
                    [session_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(text)?
                .unwrap_or((None, "[]".to_string()));
            Ok(ConversationFile {
                session_id: session_id.to_string(),
                messages: messages(db, session_id, Side::Ai)?,
                summary,
                recent_messages: serde_json::from_str(&recent).map_err(text)?,
            })
        })
    }

    /// What the user sees.
    pub fn read_ui_conversation(&self, session_id: &str) -> Result<ConversationFile, String> {
        self.read(session_id, |db| {
            Ok(ConversationFile {
                session_id: session_id.to_string(),
                messages: messages(db, session_id, Side::Ui)?,
                summary: None,
                recent_messages: Vec::new(),
            })
        })
    }

    pub fn get_messages(&self, session_id: &str) -> Result<Vec<ConversationMessage>, String> {
        self.read(session_id, |db| messages(db, session_id, Side::Ai))
    }

    /// The last thing the assistant said to the model's side of the conversation.
    pub fn last_assistant_message(
        &self,
        session_id: &str,
    ) -> Result<Option<ConversationMessage>, String> {
        self.read(session_id, |db| {
            db.query_row(
                "SELECT id, role, content, timestamp FROM messages
                 WHERE session_id = ?1 AND ai_seq IS NOT NULL AND role = 'assistant'
                 ORDER BY ai_seq DESC LIMIT 1",
                [session_id],
                message_from_row,
            )
            .optional()
            .map_err(text)
        })
    }

    pub fn write_session_diff(
        &self,
        session_id: &str,
        message_id: &str,
        diff: Vec<SessionFileDiff>,
    ) -> Result<(), String> {
        self.write_session_diff_with_snapshot(session_id, message_id, diff, None)
    }

    /// Record the per-turn file diff and the post-turn tree used to produce it.
    pub fn write_session_diff_with_snapshot(
        &self,
        session_id: &str,
        message_id: &str,
        diff: Vec<SessionFileDiff>,
        snapshot_hash: Option<String>,
    ) -> Result<(), String> {
        let turn = SessionTurnDiff { message_id: message_id.to_string(), snapshot_hash, diff };
        self.write(|tx| {
            self.open(tx, session_id)?;
            insert_diff(tx, session_id, &turn)
        })?;
        self.touch_session(session_id);
        Ok(())
    }

    /// The diff of one message, or of the last turn that has one.
    pub fn get_session_diff(
        &self,
        session_id: &str,
        message_id: Option<&str>,
    ) -> Result<Vec<SessionFileDiff>, String> {
        self.read(session_id, |db| {
            let diff: Option<String> = db
                .query_row(
                    "SELECT diff FROM diffs
                     WHERE session_id = ?1 AND (?2 IS NULL OR message_id = ?2)
                     ORDER BY seq DESC LIMIT 1",
                    params![session_id, message_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(text)?;
            diff.map_or_else(|| Ok(Vec::new()), |diff| serde_json::from_str(&diff).map_err(text))
        })
    }

    pub fn compact_conversation(&self, session_id: &str, summary: String) -> Result<(), String> {
        self.compact_conversation_with_recent_messages(session_id, &summary, &[])
    }

    /// Replace the persisted AI conversation with a summary and a
    /// "recent" tail (preserved verbatim) carried as a string. The
    /// string is wrapped in a single `<recent-context>` system
    /// message inside `messages`. Kept for back-compat with callers
    /// that already have a serialized tail. New callers should
    /// prefer `compact_conversation_with_recent_messages` so the
    /// tail is replayed as real conversation messages on the next
    /// turn instead of a JSON blob in a system message.
    pub fn compact_conversation_with_recent(
        &self,
        session_id: &str,
        summary: &str,
        recent: &str,
    ) -> Result<(), String> {
        let recent_messages: Vec<ConversationMessage> = if recent.trim().is_empty() {
            Vec::new()
        } else {
            vec![ConversationMessage {
                id: format!("recent-{}", uuid::Uuid::new_v4()),
                role: "system".to_string(),
                content: format!("<recent-context>\n{recent}\n</recent-context>"),
                timestamp: chrono::Utc::now().to_rfc3339(),
            }]
        };
        self.compact_conversation_with_recent_messages(session_id, summary, &recent_messages)
    }

    /// Replace the persisted AI conversation with a summary and a
    /// structured list of recent-tail messages. Mirrors opencode's
    /// `tail_start_id` / `recent` selection: after compaction, the
    /// runner replays the `recent_messages` between a synthetic
    /// summary user-message and any post-tail user input, so the
    /// model sees the recent turn verbatim rather than as a JSON
    /// blob in a system message. The user's side is left intact and
    /// gets a new system-role entry that records the compaction
    /// summary so the chat panel can render the checkpoint.
    /// Tauri callers that drive compaction from the UI can pass
    /// an empty `recent_messages` to wipe the AI context.
    pub fn compact_conversation_with_recent_messages(
        &self,
        session_id: &str,
        summary: &str,
        recent_messages: &[ConversationMessage],
    ) -> Result<(), String> {
        let checkpoint = ConversationMessage {
            id: format!("compaction-{}", uuid::Uuid::new_v4()),
            role: "system".to_string(),
            content: format!("<conversation-checkpoint>\n{summary}\n</conversation-checkpoint>"),
            timestamp: chrono::Utc::now().to_rfc3339(),
        };
        let recent = serde_json::to_string(recent_messages).map_err(text)?;
        self.write(|tx| {
            self.open(tx, session_id)?;
            tx.execute(
                "UPDATE conversations SET summary = ?2, recent = ?3 WHERE session_id = ?1",
                params![session_id, summary, recent],
            )
            .map_err(text)?;
            tx.execute(
                "UPDATE messages SET ai_seq = NULL WHERE session_id = ?1 AND ai_seq IS NOT NULL",
                [session_id],
            )
            .map_err(text)?;
            tx.execute("DELETE FROM messages WHERE session_id = ?1 AND ui_seq IS NULL", [session_id])
                .map_err(text)?;
            insert_message(tx, session_id, &checkpoint, false, true)
        })?;
        self.touch_session(session_id);
        Ok(())
    }

    /// Starts `to` with what was said in `from`: all of it, or the first
    /// `first` messages.
    pub fn copy_conversation(
        &self,
        from: &str,
        to: &str,
        first: Option<usize>,
    ) -> Result<(), String> {
        self.write(|tx| {
            self.open(tx, from)?;
            remove(tx, to)?;
            // A compacted conversation counts differently, so with `first` both
            // sides start from what the user sees.
            if let Some(first) = first {
                insert_conversation(tx, to, None, &[])?;
                tx.execute(
                    "INSERT INTO messages (session_id, id, role, content, timestamp, ai_seq, ui_seq)
                     SELECT ?2, id, role, content, timestamp, ui_seq, ui_seq FROM messages
                     WHERE session_id = ?1 AND ui_seq IS NOT NULL ORDER BY ui_seq LIMIT ?3",
                    params![from, to, i64::try_from(first).unwrap_or(i64::MAX)],
                )
                .map_err(text)?;
                return Ok(());
            }
            tx.execute(
                "INSERT INTO conversations (session_id, summary, recent)
                 SELECT ?2, summary, recent FROM conversations WHERE session_id = ?1",
                params![from, to],
            )
            .map_err(text)?;
            tx.execute(
                "INSERT INTO messages (session_id, id, role, content, timestamp, ai_seq, ui_seq)
                 SELECT ?2, id, role, content, timestamp, ai_seq, ui_seq FROM messages
                 WHERE session_id = ?1 ORDER BY row",
                params![from, to],
            )
            .map_err(text)?;
            Ok(())
        })
    }

    pub fn delete_conversation(&self, session_id: &str) -> Result<(), String> {
        self.write(|tx| remove(tx, session_id))?;
        self.activity_touches.lock().remove(session_id);
        for file in ["json", "ui.json", "diffs.json", "lock"] {
            let path = self.base_dir.join(format!("{session_id}.{file}"));
            if path.exists() {
                std::fs::remove_file(&path)
                    .map_err(|e| format!("Failed to delete conversation file: {e}"))?;
            }
        }
        Ok(())
    }

    /// Runs `work` as one change: all of it is saved, or nothing.
    fn write<T>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        self.with_connection(|connection| {
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(text)?;
            let result = work(&tx)?;
            tx.commit().map_err(text)?;
            Ok(result)
        })
        .map_err(|error| format!("Failed to save the conversation: {error}"))
    }

    fn read<T>(
        &self,
        session_id: &str,
        work: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, String> {
        let is_old = self.with_connection(|db| {
            Ok(!is_known(db, session_id)? && self.old_file(session_id, "json").exists())
        })?;
        if is_old {
            self.write(|tx| self.open(tx, session_id))?;
        }
        // One view of the data, even while another process saves.
        self.with_connection(|connection| work(&*connection.transaction().map_err(text)?))
            .map_err(|error| format!("Failed to read the conversation: {error}"))
    }

    fn with_connection<T>(
        &self,
        work: impl FnOnce(&mut Connection) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut connection = self.connection.lock();
        if connection.is_none() {
            *connection = Some(open_database(&self.base_dir.join("conversations.sqlite"))?);
        }
        work(connection.as_mut().ok_or("the conversation database is closed")?)
    }

    /// Makes sure that the conversation is in the database. One from before the
    /// database existed is read from its files, which stay as they are.
    fn open(&self, tx: &Transaction<'_>, session_id: &str) -> Result<(), String> {
        if is_known(tx, session_id)? {
            return Ok(());
        }
        let ai: Option<ConversationFile> = read_json(&self.old_file(session_id, "json"))?;
        let ui: Option<ConversationFile> = read_json(&self.old_file(session_id, "ui.json"))?;
        let diffs: Option<SessionDiffFile> = read_json(&self.old_file(session_id, "diffs.json"))?;

        let Some(ai) = ai else {
            insert_conversation(tx, session_id, None, &[])?;
            for message in ui.iter().flat_map(|ui| &ui.messages) {
                insert_message(tx, session_id, message, false, true)?;
            }
            return Ok(());
        };
        insert_conversation(tx, session_id, ai.summary.as_deref(), &ai.recent_messages)?;
        let ui = ui.map_or_else(|| ai.messages.clone(), |ui| ui.messages);
        for message in &ui {
            insert_message(tx, session_id, message, false, true)?;
        }
        for message in &ai.messages {
            let shared = tx
                .execute(
                    "UPDATE messages SET ai_seq = (
                         SELECT COALESCE(MAX(ai_seq), 0) + 1 FROM messages WHERE session_id = ?1
                     ) WHERE session_id = ?1 AND id = ?2 AND content = ?3 AND ai_seq IS NULL",
                    params![session_id, message.id, message.content],
                )
                .map_err(text)?;
            if shared == 0 {
                insert_message(tx, session_id, message, true, false)?;
            }
        }
        for turn in diffs.iter().flat_map(|diffs| &diffs.turns) {
            insert_diff(tx, session_id, turn)?;
        }
        Ok(())
    }

    fn old_file(&self, session_id: &str, extension: &str) -> PathBuf {
        self.base_dir.join(format!("{session_id}.{extension}"))
    }

    fn touch_session(&self, session_id: &str) {
        let Some(db_path) = self.db_path.as_ref() else {
            return;
        };
        {
            let mut touches = self.activity_touches.lock();
            if touches
                .get(session_id)
                .is_some_and(|last| last.elapsed() < std::time::Duration::from_secs(1))
            {
                return;
            }
            touches.retain(|_, last| last.elapsed() < std::time::Duration::from_secs(1));
            touches.insert(session_id.to_string(), std::time::Instant::now());
        }
        let result = crate::database::Database::new(db_path.clone())
            .map_err(|error| error.to_string())
            .and_then(|db| {
                db.init()?;
                crate::database::SessionRepository::touch(&db, session_id)
            });
        if let Err(error) = result {
            tracing::warn!(session_id, error, "failed to update session activity time");
        }
    }
}

impl From<Message> for ConversationMessage {
    fn from(message: Message) -> Self {
        Self {
            id: message.id,
            role: match message.role {
                MessageRole::User => "user".to_string(),
                MessageRole::Assistant => "assistant".to_string(),
                MessageRole::System => "system".to_string(),
            },
            content: message.content,
            timestamp: message.timestamp.to_rfc3339(),
        }
    }
}

#[derive(Clone, Copy)]
enum Side {
    Ai,
    Ui,
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn open_database(path: &Path) -> Result<Connection, String> {
    let db = Connection::open(path).map_err(text)?;
    db.busy_timeout(std::time::Duration::from_secs(10)).map_err(text)?;
    // With WAL a save writes only what changed, and a process that dies in the
    // middle of one leaves everything saved before it.
    db.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(())).map_err(text)?;
    db.execute_batch(
        "PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS conversations (
             session_id TEXT PRIMARY KEY,
             summary TEXT,
             recent TEXT NOT NULL DEFAULT '[]'
         );
         -- A message has a place in what the model sees, in what the user sees, or in both.
         CREATE TABLE IF NOT EXISTS messages (
             row INTEGER PRIMARY KEY,
             session_id TEXT NOT NULL,
             id TEXT NOT NULL,
             role TEXT NOT NULL,
             content TEXT NOT NULL,
             timestamp TEXT NOT NULL,
             ai_seq INTEGER,
             ui_seq INTEGER
         );
         CREATE INDEX IF NOT EXISTS messages_id ON messages (session_id, id);
         CREATE INDEX IF NOT EXISTS messages_ai ON messages (session_id, ai_seq);
         CREATE INDEX IF NOT EXISTS messages_ui ON messages (session_id, ui_seq);
         CREATE TABLE IF NOT EXISTS diffs (
             seq INTEGER PRIMARY KEY AUTOINCREMENT,
             session_id TEXT NOT NULL,
             message_id TEXT NOT NULL,
             snapshot_hash TEXT,
             diff TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS diffs_session ON diffs (session_id, message_id);",
    )
    .map_err(text)?;
    Ok(db)
}

fn is_known(db: &Connection, session_id: &str) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM conversations WHERE session_id = ?1)",
        [session_id],
        |row| row.get(0),
    )
    .map_err(text)
}

fn remove(tx: &Transaction<'_>, session_id: &str) -> Result<(), String> {
    for table in ["messages", "diffs", "conversations"] {
        tx.execute(&format!("DELETE FROM {table} WHERE session_id = ?1"), [session_id])
            .map_err(text)?;
    }
    Ok(())
}

fn insert_conversation(
    tx: &Transaction<'_>,
    session_id: &str,
    summary: Option<&str>,
    recent: &[ConversationMessage],
) -> Result<(), String> {
    tx.execute(
        "INSERT INTO conversations (session_id, summary, recent) VALUES (?1, ?2, ?3)",
        params![session_id, summary, serde_json::to_string(recent).map_err(text)?],
    )
    .map_err(text)?;
    Ok(())
}

fn insert_message(
    tx: &Transaction<'_>,
    session_id: &str,
    message: &ConversationMessage,
    for_model: bool,
    for_user: bool,
) -> Result<(), String> {
    tx.prepare_cached(
        "INSERT INTO messages (session_id, id, role, content, timestamp, ai_seq, ui_seq)
         VALUES (?1, ?2, ?3, ?4, ?5,
             CASE WHEN ?6 THEN
                 (SELECT COALESCE(MAX(ai_seq), 0) + 1 FROM messages WHERE session_id = ?1) END,
             CASE WHEN ?7 THEN
                 (SELECT COALESCE(MAX(ui_seq), 0) + 1 FROM messages WHERE session_id = ?1) END)",
    )
    .and_then(|mut insert| {
        insert.execute(params![
            session_id,
            message.id,
            message.role,
            message.content,
            message.timestamp,
            for_model,
            for_user
        ])
    })
    .map_err(text)?;
    Ok(())
}

fn insert_diff(tx: &Transaction<'_>, session_id: &str, turn: &SessionTurnDiff) -> Result<(), String> {
    tx.execute(
        "DELETE FROM diffs WHERE session_id = ?1 AND message_id = ?2",
        params![session_id, turn.message_id],
    )
    .map_err(text)?;
    tx.execute(
        "INSERT INTO diffs (session_id, message_id, snapshot_hash, diff) VALUES (?1, ?2, ?3, ?4)",
        params![
            session_id,
            turn.message_id,
            turn.snapshot_hash,
            serde_json::to_string(&turn.diff).map_err(text)?
        ],
    )
    .map_err(text)?;
    Ok(())
}

fn messages(
    db: &Connection,
    session_id: &str,
    side: Side,
) -> Result<Vec<ConversationMessage>, String> {
    let seq = match side {
        Side::Ai => "ai_seq",
        Side::Ui => "ui_seq",
    };
    let mut query = db
        .prepare_cached(&format!(
            "SELECT id, role, content, timestamp FROM messages
             WHERE session_id = ?1 AND {seq} IS NOT NULL ORDER BY {seq}"
        ))
        .map_err(text)?;
    let rows = query.query_map([session_id], message_from_row).map_err(text)?;
    rows.collect::<Result<_, _>>().map_err(text)
}

fn message_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConversationMessage> {
    Ok(ConversationMessage {
        id: row.get(0)?,
        role: row.get(1)?,
        content: row.get(2)?,
        timestamp: row.get(3)?,
    })
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("{} cannot be read: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{} cannot be read: {error}", path.display())),
    }
}

pub fn create_conversation_service(base_dir: PathBuf) -> Arc<ConversationService> {
    ConversationService::new(base_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentSession, Database, Project, ProjectRepository, SessionRepository};

    #[test]
    fn message_writes_touch_session_activity() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("arachne.sqlite");
        let db = Database::new(db_path.clone()).unwrap();
        db.init().unwrap();
        let project = Project {
            id: "p".to_string(),
            path: root.path().to_string_lossy().to_string(),
            name: "project".to_string(),
            tech_stack: vec![],
            created_at: chrono::Utc::now(),
        };
        ProjectRepository::insert(&db, &project).unwrap();
        let mut session = AgentSession::new(
            project.id,
            project.path,
            "test".to_string(),
            "test".to_string(),
        );
        let old = chrono::Utc::now() - chrono::Duration::days(1);
        session.created_at = old;
        session.last_edited_at = Some(old);
        SessionRepository::insert(&db, &session).unwrap();

        let conversations =
            ConversationService::new_with_db(root.path().join("conversations"), db_path);
        conversations.create_conversation(&session.id).unwrap();
        conversations
            .append_message(&session.id, MessageRole::User, "hello".to_string())
            .unwrap();

        let updated = SessionRepository::find_by_id(&db, &session.id)
            .unwrap()
            .unwrap();
        assert!(updated.last_edited_at.unwrap() > old);
    }

    fn conversations(root: &Path) -> Arc<ConversationService> {
        ConversationService::new(root.join("conversations"))
    }

    fn contents(messages: &[ConversationMessage]) -> Vec<&str> {
        messages.iter().map(|message| message.content.as_str()).collect()
    }

    /// The bytes that one save adds to the write-ahead log.
    fn bytes_of_one_save(service: &ConversationService, root: &Path) -> u64 {
        let database = root.join("conversations/conversations.sqlite");
        let other = Connection::open(database).unwrap();
        other.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
        service.append_message("s", MessageRole::User, "one more".into()).unwrap();
        std::fs::metadata(root.join("conversations/conversations.sqlite-wal")).unwrap().len()
    }

    #[test]
    fn a_save_costs_the_same_in_a_long_conversation() {
        let root = tempfile::tempdir().unwrap();
        let service = conversations(root.path());
        let fill = |count: usize| {
            service
                .write(|tx| {
                    self::remove(tx, "s")?;
                    insert_conversation(tx, "s", None, &[])?;
                    for number in 0..count {
                        let content = format!("message {number} {}", "x".repeat(400));
                        let message = Message::new("s".into(), MessageRole::User, content);
                        insert_message(tx, "s", &message.into(), true, true)?;
                    }
                    Ok(())
                })
                .unwrap();
        };
        fill(10);
        let short = bytes_of_one_save(&service, root.path());
        fill(5_000);
        let long = bytes_of_one_save(&service, root.path());
        assert!(short > 0);
        assert!(long <= short * 2, "short: {short} bytes, long: {long} bytes");
    }

    #[test]
    fn an_old_conversation_opens_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("conversations");
        std::fs::create_dir_all(&folder).unwrap();
        let message = |id: &str, role: &str, content: &str| {
            serde_json::json!({
                "id": id, "role": role, "content": content, "timestamp": "2026-01-01T00:00:00Z",
            })
        };
        // Compacted after "two": the model has a summary and a tail, the user has it all.
        let ai = serde_json::json!({
            "session_id": "s",
            "summary": "one and two",
            "recent_messages": [message("2", "assistant", "two")],
            "messages": [message("3", "user", "three")],
        });
        let ui = serde_json::json!({
            "session_id": "s",
            "summary": null,
            "messages": [
                message("1", "user", "one"),
                message("2", "assistant", "two"),
                message("c", "system", "checkpoint"),
                message("3", "user", "three"),
            ],
        });
        let diffs = serde_json::json!({ "session_id": "s", "turns": [{ "message_id": "2", "diff": [] }] });
        std::fs::write(folder.join("s.json"), ai.to_string()).unwrap();
        std::fs::write(folder.join("s.ui.json"), ui.to_string()).unwrap();
        std::fs::write(folder.join("s.diffs.json"), diffs.to_string()).unwrap();
        // Left behind by a process that died. It used to block the session.
        std::fs::write(folder.join("s.lock"), "").unwrap();

        let service = conversations(root.path());
        service.append_message("s", MessageRole::Assistant, "four".into()).unwrap();
        let ai = service.read_ai_conversation("s").unwrap();
        assert_eq!(ai.summary.as_deref(), Some("one and two"));
        assert_eq!(contents(&ai.recent_messages), ["two"]);
        assert_eq!(contents(&ai.messages), ["three", "four"]);
        let ui = service.read_ui_conversation("s").unwrap();
        assert_eq!(contents(&ui.messages), ["one", "two", "checkpoint", "three", "four"]);

        service.delete_conversation("s").unwrap();
        assert!(conversations(root.path()).read_ui_conversation("s").unwrap().messages.is_empty());
        assert!(!folder.join("s.json").exists());
    }

    #[test]
    fn a_failed_save_keeps_what_was_there() {
        let root = tempfile::tempdir().unwrap();
        let service = conversations(root.path());
        service.append_message("s", MessageRole::User, "kept".into()).unwrap();
        let failed: Result<(), String> = service.write(|tx| {
            remove(tx, "s")?;
            Err("the disk is full".into())
        });
        assert!(failed.is_err());
        assert_eq!(contents(&conversations(root.path()).get_messages("s").unwrap()), ["kept"]);
    }

    #[test]
    fn compaction_and_copies_keep_both_sides() {
        let root = tempfile::tempdir().unwrap();
        let service = conversations(root.path());
        service.append_message("s", MessageRole::User, "one".into()).unwrap();
        service.upsert_message_content("s", "a", MessageRole::Assistant, "tw").unwrap();
        let recent = service.get_messages("s").unwrap()[..1].to_vec();
        service.compact_conversation_with_recent_messages("s", "sum", &recent).unwrap();
        // The answer goes on after the compaction.
        service.upsert_message_content("s", "a", MessageRole::Assistant, "two").unwrap();
        service.append_ui_message("s", MessageRole::Assistant, "error".into()).unwrap();

        service.copy_conversation("s", "all", None).unwrap();
        for id in ["s", "all"] {
            let ai = service.read_ai_conversation(id).unwrap();
            assert_eq!(ai.summary.as_deref(), Some("sum"));
            assert_eq!(contents(&ai.recent_messages), ["one"]);
            assert_eq!(contents(&ai.messages), ["two"]);
            assert_eq!(service.last_assistant_message(id).unwrap().unwrap().content, "two");
            let ui = service.read_ui_conversation(id).unwrap().messages;
            assert_eq!(contents(&ui)[..2], ["one", "two"]);
            assert_eq!((ui.len(), ui[3].content.as_str()), (4, "error"));
        }
        service.copy_conversation("s", "start", Some(2)).unwrap();
        assert_eq!(contents(&service.get_messages("start").unwrap()), ["one", "two"]);
        assert!(service.read_ai_conversation("start").unwrap().summary.is_none());
    }

    #[test]
    fn two_processes_can_write_the_same_conversation() {
        let root = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                // Each service has its own connection, as each process does.
                let service = conversations(root.path());
                scope.spawn(move || {
                    for _ in 0..50 {
                        service.append_message("s", MessageRole::User, "hello".into()).unwrap();
                    }
                });
            }
        });
        assert_eq!(conversations(root.path()).get_messages("s").unwrap().len(), 100);
    }
}
