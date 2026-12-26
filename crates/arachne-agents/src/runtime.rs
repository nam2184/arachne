//! Runs sessions for a front end: the terminal, or an editor over ACP.
//!
//! It puts together what the desktop's `AgentService` puts together, without
//! the desktop: providers, permissions, sandbox, tool servers and compaction.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::llm::providers::{provider_for_config, quick_provider_for_config};
use crate::llm::subagent_registry::Posted;
use crate::llm::SubagentRegistry;
use crate::permission_v2::{
    ruleset_from_runtime_config, PermissionRequest, PermissionRule, PermissionService, RequestId,
    UserReply,
};
use crate::sandbox::SandboxPolicy;
use crate::tools::SandboxedContext;
use crate::{
    CompactionConfig, CompactionService, ConversationService, McpServerConfig, MessageRole,
    ModelRegistry, PermissionMode, ProviderRegistry, ProviderService, RuntimeConfig,
    SessionCancelToken, SessionError, SessionEventSink, SessionRunner, SessionService, Subagent,
};

/// A drawing or a large change takes many more steps than a chat. The runner
/// stops an agent that repeats itself long before this.
const MOST_STEPS: u32 = 400;

/// Called when a tool needs the user's word. Answer with [`AgentRuntime::reply`].
pub type AskUser = Arc<dyn Fn(PermissionRequest) + Send + Sync>;

pub struct AgentRuntime {
    config_dir: PathBuf,
    snapshots: PathBuf,
    sessions: Arc<SessionService>,
    conversations: Arc<ConversationService>,
    providers: Arc<ProviderService>,
    subagents: Arc<SubagentRegistry>,
    permissions: Mutex<HashMap<String, Arc<PermissionService>>>,
    active: Mutex<HashMap<String, SessionCancelToken>>,
    ask: AskUser,
}

/// One message from the user, and the terms on which the agent answers it.
pub struct Turn {
    pub session_id: String,
    pub text: String,
    pub mode: PermissionMode,
    /// Ask before every change, command and tool server call.
    pub ask_first: bool,
    /// Think as little as the model allows: someone waits for the first word.
    pub is_quick: bool,
    /// Records what each step changes in the folder, for `arachne session diff`. It starts git several
    /// times before the model hears anything, so a client with its own history goes without.
    pub keeps_diff: bool,
    /// Tool servers in addition to the configured ones.
    pub servers: BTreeMap<String, McpServerConfig>,
    pub events: SessionEventSink,
}

#[derive(Debug, PartialEq)]
pub enum TurnEnd {
    Answered(String),
    Stopped,
}

impl AgentRuntime {
    pub fn new(
        config_dir: PathBuf,
        data_dir: &Path,
        sessions: Arc<SessionService>,
        conversations: Arc<ConversationService>,
        ask: AskUser,
    ) -> Arc<Self> {
        crate::tool_images::remove_old();
        let database = data_dir.join("arachne.sqlite");
        Arc::new(Self {
            config_dir,
            snapshots: data_dir.join("snapshots"),
            sessions,
            conversations,
            providers: ProviderService::new(database),
            subagents: SubagentRegistry::new(),
            permissions: Mutex::default(),
            active: Mutex::default(),
            ask,
        })
    }

    pub fn providers(&self) -> &Arc<ProviderService> {
        &self.providers
    }

    pub async fn run(&self, turn: Turn) -> Result<TurnEnd, String> {
        let id = turn.session_id.as_str();
        let session = self
            .sessions
            .get_session(id)?
            .ok_or_else(|| format!("session not found: {id}"))?;
        let cancellation = SessionCancelToken::new();
        // An agent that has answered and waits for its subagents makes room.
        if self.subagents.release(id) {
            self.subagents.until_free(|| !self.active.lock().contains_key(id)).await;
        }
        {
            let mut active = self.active.lock();
            if active.contains_key(id) {
                return Err(format!("session already has an active run: {id}"));
            }
            active.insert(id.to_string(), cancellation.clone());
        }
        let _active = Active { runtime: self, id };
        let _run = self.sessions.acquire_run(id)?;

        let config = self
            .providers
            .config_or_catalog(&session.provider)
            .ok_or_else(|| format!("Arachne does not know the provider {}", session.provider))?;
        let connect = if turn.is_quick { quick_provider_for_config } else { provider_for_config };
        let provider = connect(&config)
            .ok_or_else(|| format!("Arachne cannot connect to {}", session.provider))?;
        let providers = Arc::new(ProviderRegistry::new());
        providers.register(provider).await;

        self.conversations
            .append_message(id, MessageRole::User, turn.text)?;

        let models =
            Arc::new(ModelRegistry::from_embedded_json().with_catalog_provider(&session.provider));
        let compactor = CompactionService::new(
            Arc::clone(&self.conversations),
            Arc::clone(&providers),
            Arc::clone(&models),
            CompactionConfig::default(),
        );
        let mut settings = self.settings(&session.directory);
        settings.mcp.servers.extend(turn.servers);
        let permissions = self.permissions_for(id, &settings, turn.ask_first);
        let mut sandbox = SandboxPolicy::new(PathBuf::from(&session.directory));
        for root in permissions.external_roots() {
            sandbox = sandbox.with_external(root);
        }
        let tools = SandboxedContext::new(sandbox, Arc::clone(&permissions))
            .with_runtime_config(settings.clone())
            .with_caller_session(id.to_string(), Arc::clone(&self.sessions));
        let mut runner = SessionRunner::with_model_registry(
            Arc::clone(&self.sessions),
            Arc::clone(&self.conversations),
            providers,
            models,
        )
        .with_compactor(compactor)
        .with_runtime_config(settings)
        .with_permissions(permissions)
        .with_sandboxed_context(Arc::new(tools))
        .with_event_sink(turn.events)
        .with_subagent_registry(Arc::clone(&self.subagents))
        .with_cancellation(cancellation)
        .with_max_turns(MOST_STEPS)
        .with_mode(turn.mode);
        if turn.keeps_diff {
            runner = runner.with_snapshot_base_dir(self.snapshots.clone());
        }

        match runner.run(id).await {
            Ok(result) if result.stopped => Ok(TurnEnd::Stopped),
            Ok(_) => Ok(TurnEnd::Answered(self.last_answer(id)?)),
            Err(error) => Err(match error {
                SessionError::Provider(message) => message,
                SessionError::StepLimitExceeded { limit, .. } => {
                    format!("Stopped after {limit} steps")
                }
                other => other.to_string(),
            }),
        }
    }

    /// Stops a running answer. Questions to the user count as refused. Its
    /// subagents in the background go on, unless they are all that still runs.
    pub fn cancel(&self, session_id: &str) -> bool {
        let is_waiting = self.subagents.is_waiting(session_id);
        let cancellation = self.active.lock().get(session_id).cloned();
        if is_waiting || cancellation.is_none() {
            self.subagents.cancel_children(session_id);
        }
        let Some(cancellation) = cancellation else {
            return false;
        };
        cancellation.cancel();
        let permissions = self.permissions.lock().get(session_id).cloned();
        if let Some(permissions) = permissions {
            permissions.reject_pending();
        }
        true
    }

    /// Stops a session with everything it started.
    pub fn cancel_all(&self, session_id: &str) {
        self.subagents.cancel_children(session_id);
        self.cancel(session_id);
    }

    /// The subagents that a session started, oldest first.
    pub fn subagents(&self, session_id: &str) -> Result<Vec<Subagent>, String> {
        self.sessions.settle_subagents(session_id)?;
        self.sessions.subagents(session_id)
    }

    pub fn stop_subagent(&self, session_id: &str, id: &str) -> Result<(), String> {
        self.live_subagent(session_id, id)?;
        self.subagents.cancel(id);
        Ok(())
    }

    /// Tells a subagent something while it works. One that has ended is set to
    /// work again by the agent that started it.
    pub fn message_subagent(&self, session_id: &str, id: &str, text: &str) -> Result<(), String> {
        self.live_subagent(session_id, id)?;
        match self.subagents.post(id, text) {
            Posted::Queued => Ok(()),
            Posted::Closing | Posted::NotRunning => Err(format!("{id} has ended")),
        }
    }

    fn live_subagent(&self, session_id: &str, id: &str) -> Result<(), String> {
        match self.subagents.live_children(session_id).iter().any(|child| child == id) {
            true => Ok(()),
            false => Err(format!("no subagent of this session runs as {id}")),
        }
    }

    pub fn reply(&self, session_id: &str, request: &RequestId, reply: UserReply) {
        let permissions = self.permissions.lock().get(session_id).cloned();
        if let Some(permissions) = permissions {
            // The question may be gone because the user stopped the answer.
            let _ = permissions.reply(request, reply);
        }
    }

    /// What the agent said last, without its tool calls.
    fn last_answer(&self, session_id: &str) -> Result<String, String> {
        let last = self.conversations.last_assistant_message(session_id)?;
        Ok(last.map(|m| visible_text(&m.content)).unwrap_or_default())
    }

    fn permissions_for(
        &self,
        session_id: &str,
        settings: &RuntimeConfig,
        ask_first: bool,
    ) -> Arc<PermissionService> {
        let mut rules = ruleset_from_runtime_config(settings);
        if ask_first {
            for change in ["edit", "write", "apply_patch", "bash", "mcp"] {
                rules.rules.push(PermissionRule::ask(change, "*"));
            }
        }
        let mut all = self.permissions.lock();
        if let Some(service) = all.get(session_id) {
            service.replace_base_ruleset(rules);
            return Arc::clone(service);
        }
        let (service, mut requests) = PermissionService::new(session_id, rules);
        let ask = Arc::clone(&self.ask);
        tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                ask(request);
            }
        });
        all.insert(session_id.to_string(), Arc::clone(&service));
        service
    }

    /// The layers the desktop uses, in its order: global, project, app.
    fn settings(&self, directory: &str) -> RuntimeConfig {
        let mut settings = RuntimeConfig::default();
        for file in [
            self.config_dir.join("config.json"),
            crate::paths::project_config_file(directory),
        ] {
            if !file.exists() {
                continue;
            }
            match RuntimeConfig::load(&file) {
                Ok(layer) => settings.merge(layer),
                Err(error) => {
                    tracing::warn!(file = %file.display(), %error, "ignored a settings file");
                }
            }
        }
        let app: AppSettings = std::fs::read(self.config_dir.join("settings.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        settings.mcp.servers.extend(app.mcp_servers);
        if let Some(url) = app.searxng_base_url.filter(|url| !url.trim().is_empty()) {
            settings.websearch.searxng_base_url = Some(url);
        }
        settings
    }
}

/// The part of the desktop's `settings.json` that concerns the agent.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct AppSettings {
    searxng_base_url: Option<String>,
    mcp_servers: BTreeMap<String, McpServerConfig>,
}

struct Active<'a> {
    runtime: &'a AgentRuntime,
    id: &'a str,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.runtime.active.lock().remove(self.id);
        // The next message may wait for this.
        self.runtime.subagents.wake();
    }
}

/// The text of a stored message, which is plain or a list of parts.
pub fn visible_text(content: &str) -> String {
    let parts: Vec<crate::llm::ContentPart> = match serde_json::from_str(content) {
        Ok(parts) => parts,
        Err(_) => return content.to_string(),
    };
    parts
        .iter()
        .filter_map(|part| match part {
            crate::llm::ContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
