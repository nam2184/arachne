//! `arachne acp`: the Agent Client Protocol, so that an editor or app can run
//! Arachne. One JSON-RPC message per line on stdin and stdout.
//!
//! <https://agentclientprotocol.com>

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use arachne_agents::llm::providers::catalog::catalog;
use arachne_agents::llm::{ContentPart, LlmEvent, ToolResultValue, Usage};
use arachne_agents::permission_v2::{PermissionRequest, RequestId, UserReply};
use arachne_agents::runtime::{visible_text, AgentRuntime, Turn, TurnEnd};
use arachne_agents::{
    tool_images, AgentSession, McpServerConfig, McpTransport, SessionRunEvent,
};
use clap::ValueEnum;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::app::ArachneApp;
use crate::commands::chat::{choose, new_session, Mode};

const INVALID_PARAMS: i64 = -32602;
const METHOD_NOT_FOUND: i64 = -32601;
const INTERNAL: i64 = -32603;

struct Failure(i64, String);

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure(INTERNAL, message)
    }
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Failure(INTERNAL, format!("{error:#}"))
    }
}

/// The option for how long the model thinks before it answers.
const THINKING: &str = "thinking";

/// What the client set for an open session. The rest is in the database.
struct Open {
    mode: Mode,
    servers: BTreeMap<String, McpServerConfig>,
    is_quick: bool,
}

#[derive(Clone)]
struct Call {
    id: String,
    name: String,
    input: Value,
}

struct Server<'a> {
    app: &'a ArachneApp,
    runtime: Arc<AgentRuntime>,
    client: Arc<Client>,
}

/// The parts that running answers use as well.
#[derive(Default)]
struct Client {
    open: Mutex<HashMap<String, Open>>,
    /// Tool calls without a result yet, by session, oldest first.
    calls: Mutex<HashMap<String, Vec<Call>>>,
    /// The client asked for what subagents do, step by step.
    shows_subagents: AtomicBool,
    /// Questions sent to the client, by the id of the request.
    questions: Mutex<HashMap<u64, (String, RequestId)>>,
}

pub fn serve(app: &ArachneApp) -> Result<()> {
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let client = Arc::new(Client::default());
    let asker = Arc::clone(&client);
    let server = Server {
        app,
        runtime: app.runtime(Arc::new(move |request| asker.ask(&request))),
        client,
    };
    let (lines, mut messages) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if !line.trim().is_empty() && lines.send(line).is_err() {
                break;
            }
        }
    });
    tokio.block_on(async {
        while let Some(line) = messages.recv().await {
            match serde_json::from_str::<Value>(&line) {
                Ok(message) => server.receive(message),
                Err(error) => send(&json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": error.to_string() },
                })),
            }
        }
        // The client is gone, so nobody waits for the answers any more.
        let open: Vec<String> = server.client.open.lock().keys().cloned().collect();
        for session in open {
            server.runtime.cancel_all(&session);
        }
    });
    tokio.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}

fn send(message: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{message}").and_then(|()| out.flush());
}

fn respond(id: &Value, outcome: Result<Value, Failure>) {
    send(&match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(Failure(code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }),
    });
}

fn update(session_id: &str, update: Value) {
    send(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": session_id, "update": update },
    }));
}

/// An update from a subagent of `parent`.
fn update_from_subagent(subagent: &str, parent: &str, update: Value) {
    send(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": subagent,
            "update": update,
            "_meta": { "arachne": { "parentSessionId": parent } },
        },
    }));
}

fn text_of<'v>(params: &'v Value, key: &str) -> Result<&'v str, Failure> {
    params[key]
        .as_str()
        .ok_or_else(|| Failure(INVALID_PARAMS, format!("{key} is missing")))
}

impl Server<'_> {
    fn receive(&self, message: Value) {
        let id = message.get("id").filter(|id| !id.is_null());
        let Some(method) = message["method"].as_str() else {
            self.client.answered(&self.runtime, &message);
            return;
        };
        let params = &message["params"];
        let Some(id) = id else {
            if method == "session/cancel" {
                if let Ok(session) = text_of(params, "sessionId") {
                    self.runtime.cancel(session);
                }
            }
            return;
        };
        if method == "session/prompt" {
            if let Err(failure) = self.prompt(id.clone(), params) {
                respond(id, Err(failure));
            }
            return;
        }
        respond(id, self.answer(method, params));
    }

    fn answer(&self, method: &str, params: &Value) -> Result<Value, Failure> {
        match method {
            "initialize" => {
                let wants = &params["clientCapabilities"]["_meta"]["arachne"]["subagents"];
                self.client.shows_subagents.store(wants == &json!(true), Relaxed);
                Ok(json!({
                    "protocolVersion": 1,
                    "agentInfo": {
                        "name": "arachne",
                        "title": "Arachne",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "agentCapabilities": {
                        "loadSession": true,
                        "promptCapabilities": { "image": true, "embeddedContext": true },
                        "mcpCapabilities": { "http": true, "sse": false },
                        "sessionCapabilities": { "resume": {}, "close": {} },
                        "_meta": { "arachne": { "subagents": true } },
                    },
                    "authMethods": [],
                }))
            }
            "authenticate" => Ok(json!({})),
            "session/new" => {
                let folder = text_of(params, "cwd")?;
                let (provider, model) = choose(self.runtime.providers(), None, None)
                    // Without a provider the session can still open; the client
                    // may set the model next.
                    .unwrap_or_else(|_| ("anthropic".into(), String::new()));
                let id = new_session(self.app, Path::new(folder), provider, model, false)?;
                let mut state = self.open(&id, params)?;
                state["sessionId"] = json!(id);
                Ok(state)
            }
            "session/load" => {
                let id = text_of(params, "sessionId")?;
                let state = self.open(id, params)?;
                self.replay(id)?;
                Ok(state)
            }
            "session/resume" => self.open(text_of(params, "sessionId")?, params),
            "session/close" => {
                let id = text_of(params, "sessionId")?;
                self.runtime.cancel_all(id);
                self.client.open.lock().remove(id);
                Ok(json!({}))
            }
            "session/set_mode" => {
                let id = text_of(params, "sessionId")?;
                let name = text_of(params, "modeId")?;
                let mode = Mode::from_str(name, true)
                    .map_err(|_| Failure(INVALID_PARAMS, format!("unknown mode: {name}")))?;
                let mut open = self.client.open.lock();
                open.get_mut(id).ok_or_else(|| not_open(id))?.mode = mode;
                Ok(json!({}))
            }
            "session/set_config_option" => {
                let id = text_of(params, "sessionId")?;
                let option = text_of(params, "configId")?;
                let value = text_of(params, "value")?;
                match (option, value) {
                    ("model", _) => self.set_model(id, value)?,
                    (THINKING, "usual" | "least") => {
                        let mut open = self.client.open.lock();
                        open.get_mut(id).ok_or_else(|| not_open(id))?.is_quick = value == "least";
                    }
                    _ => {
                        let message = format!("unknown option: {option} = {value}");
                        return Err(Failure(INVALID_PARAMS, message));
                    }
                }
                Ok(json!({ "configOptions": self.options(&self.session(id)?) }))
            }
            "_arachne/subagents/list" => {
                let id = text_of(params, "sessionId")?;
                Ok(json!({ "subagents": self.runtime.subagents(id)? }))
            }
            "_arachne/subagents/stop" => {
                let id = text_of(params, "sessionId")?;
                self.runtime.stop_subagent(id, text_of(params, "subagentId")?)?;
                Ok(json!({}))
            }
            "_arachne/subagents/message" => {
                let id = text_of(params, "sessionId")?;
                let subagent = text_of(params, "subagentId")?;
                self.runtime.message_subagent(id, subagent, text_of(params, "message")?)?;
                Ok(json!({}))
            }
            _ => Err(Failure(METHOD_NOT_FOUND, format!("unknown method: {method}"))),
        }
    }

    fn session(&self, id: &str) -> Result<AgentSession, Failure> {
        self.app
            .session_service
            .get_session(id)?
            .ok_or_else(|| Failure(INVALID_PARAMS, format!("session not found: {id}")))
    }

    fn open(&self, id: &str, params: &Value) -> Result<Value, Failure> {
        let session = self.session(id)?;
        let servers = servers(&params["mcpServers"])?;
        let mode = Mode::Ask;
        self.client.open.lock().insert(
            id.to_string(),
            Open { mode, servers, is_quick: false },
        );
        let modes = [
            (Mode::Plan, "Plan", "Looks, but changes nothing"),
            (Mode::Ask, "Ask", "Asks before every change, command and outside tool"),
            (Mode::Build, "Build", "Works without asking"),
        ];
        let mode_id = |mode: Mode| format!("{mode:?}").to_lowercase();
        Ok(json!({
            "modes": {
                "currentModeId": mode_id(mode),
                "availableModes": modes.map(|(mode, name, description)| json!({
                    "id": mode_id(mode),
                    "name": name,
                    "description": description,
                })),
            },
            "configOptions": self.options(&session),
        }))
    }

    /// The models of every connected provider, named `provider/model`.
    fn options(&self, session: &AgentSession) -> Value {
        let list = catalog();
        let is_quick = self.client.open.lock().get(&session.id).is_some_and(|open| open.is_quick);
        let current = format!("{}/{}", session.provider, session.model);
        let mut options = Vec::new();
        for id in self.runtime.providers().connected() {
            let Some(entry) = list.provider(&id) else { continue };
            options.extend(entry.models.iter().map(|model| {
                json!({
                    "value": format!("{id}/{}", model.id),
                    "name": format!("{} ({})", model.name, entry.name),
                })
            }));
        }
        if !options.iter().any(|option| option["value"] == current.as_str()) {
            options.insert(0, json!({ "value": current, "name": current }));
        }
        json!([{
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": current,
            "options": options,
        }, {
            "id": THINKING,
            "name": "Thinking",
            "category": "thought_level",
            "type": "select",
            "currentValue": if is_quick { "least" } else { "usual" },
            "options": [
                { "value": "usual", "name": "As usual" },
                { "value": "least", "name": "As little as the model allows" },
            ],
        }])
    }

    fn set_model(&self, id: &str, value: &str) -> Result<(), Failure> {
        let unknown = || Failure(INVALID_PARAMS, format!("unknown model: {value}"));
        let (provider, model) = value.split_once('/').ok_or_else(unknown)?;
        if model.is_empty() || catalog().provider(provider).is_none() {
            return Err(unknown());
        }
        self.app.session_service.update_session_provider(id, provider, model)?;
        Ok(())
    }

    /// Sends what was said before, as the protocol asks of `session/load`.
    fn replay(&self, id: &str) -> Result<(), Failure> {
        let messages = self.app.conversation_service.read_ui_conversation(id)?.messages;
        for message in messages {
            if message.role == "user" {
                update(id, chunk("user_message_chunk", &message.content));
                continue;
            }
            if message.role != "assistant" {
                continue;
            }
            let Ok(parts) = serde_json::from_str::<Vec<ContentPart>>(&message.content) else {
                update(id, chunk("agent_message_chunk", &visible_text(&message.content)));
                continue;
            };
            for part in parts {
                match part {
                    ContentPart::Text { text } => update(id, chunk("agent_message_chunk", &text)),
                    ContentPart::ToolCall { id: call, name, input } => {
                        update(id, tool_call(&Call { id: call, name, input }));
                    }
                    ContentPart::ToolResult { id: call, result, .. } => {
                        update(id, tool_result(&call, &result));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn prompt(&self, request: Value, params: &Value) -> Result<(), Failure> {
        let id = text_of(params, "sessionId")?.to_string();
        let text = prompt_text(&params["prompt"])?;
        let (mode, servers, is_quick) = {
            let open = self.client.open.lock();
            let open = open.get(&id).ok_or_else(|| not_open(&id))?;
            (open.mode, open.servers.clone(), open.is_quick)
        };
        let context = {
            let session = self.session(&id)?;
            catalog().model(&session.provider, &session.model).map_or(0, |model| model.context)
        };
        let runtime = Arc::clone(&self.runtime);
        let client = Arc::clone(&self.client);
        tokio::spawn(async move {
            let shown = Arc::clone(&client);
            let main = id.clone();
            let end = runtime
                .run(Turn {
                    session_id: id.clone(),
                    text,
                    mode: mode.permission(),
                    ask_first: mode == Mode::Ask,
                    is_quick,
                    keeps_diff: false,
                    servers,
                    events: Arc::new(move |event| shown.show(&main, context, event)),
                })
                .await;
            client.close_calls(&id);
            respond(
                &request,
                match end {
                    Ok(TurnEnd::Answered(_)) => Ok(json!({ "stopReason": "end_turn" })),
                    Ok(TurnEnd::Stopped) => Ok(json!({ "stopReason": "cancelled" })),
                    Err(message) => Err(Failure(INTERNAL, message)),
                },
            );
        });
        Ok(())
    }
}

impl Client {
    /// Passes one event of a running answer on.
    fn show(&self, main: &str, context: usize, event: SessionRunEvent) {
        let SessionRunEvent::Llm { session_id, event, .. } = event else {
            return;
        };
        // What a subagent does is not part of this conversation.
        let is_main = session_id == main;
        if !is_main && !self.shows_subagents.load(Relaxed) {
            return;
        }
        let from = session_id.as_str();
        let update = |content: Value| match is_main {
            true => update(main, content),
            false => update_from_subagent(from, main, content),
        };
        match event {
            LlmEvent::TextDelta { text, .. } => {
                update(chunk("agent_message_chunk", &text));
            }
            LlmEvent::ReasoningDelta { text, .. } => {
                update(chunk("agent_thought_chunk", &text));
            }
            LlmEvent::ToolCall { id, name, input, .. } => {
                // Some calls are announced twice: as the model asks, and as it starts.
                let mut calls = self.calls.lock();
                let calls = calls.entry(session_id.clone()).or_default();
                if calls.iter().all(|call| call.id != id) {
                    let call = Call { id, name, input };
                    update(tool_call(&call));
                    calls.push(call);
                }
            }
            LlmEvent::ToolResult { id, result, .. } => {
                self.closed(from, &id);
                let result = match result {
                    ToolResultValue::Json { value } => value,
                    ToolResultValue::Text { value } => json!({ "text": value }),
                    ToolResultValue::Error { value } => json!({ "error": value }),
                    ToolResultValue::Content { value } => json!(value),
                };
                update(tool_result(&id, &result));
            }
            LlmEvent::ToolError { id, message, .. } => {
                self.closed(from, &id);
                update(tool_result(&id, &json!({ "error": message })));
            }
            LlmEvent::StepFinish { usage: Some(usage), .. }
            | LlmEvent::Finish { usage: Some(usage), .. }
                if context > 0 && is_main =>
            {
                update(json!({
                        "sessionUpdate": "usage_update",
                        "used": tokens(&usage),
                        "size": context,
                    }),
                );
            }
            _ => {}
        }
    }

    fn closed(&self, session: &str, call: &str) {
        if let Some(calls) = self.calls.lock().get_mut(session) {
            calls.retain(|open| open.id != call);
        }
    }

    /// Calls that a stop or a failure cut off never get a result.
    fn close_calls(&self, session: &str) {
        let calls = self.calls.lock().remove(session);
        for call in calls.unwrap_or_default() {
            update(session, tool_result(&call.id, &json!({ "error": "stopped" })));
        }
    }

    fn ask(&self, request: &PermissionRequest) {
        let what = request.patterns.join(", ");
        // A subagent asks through its parent, whose own calls are other ones.
        let subagent = request.metadata.as_ref().and_then(|data| data["subagent"].as_str());
        let asker = subagent.unwrap_or(&request.session_id);
        let call = self.calls.lock().get(asker).and_then(|calls| {
            let matches = |call: &&Call| {
                call.name == request.tool
                    && (is_mcp(&call.name) || call.input.to_string().contains(&as_json(&what)))
            };
            let named = |call: &&Call| call.name == request.tool;
            calls.iter().find(matches).or_else(|| calls.iter().find(named)).cloned()
        });
        // A question that belongs to no call, such as "is this a loop?", gets its own.
        let call = call.unwrap_or_else(|| Call {
            id: request.id.0.clone(),
            name: request.tool.clone(),
            input: json!({ request.permission.as_str(): what }),
        });
        let is_question = request.permission == arachne_agents::mcp::questions::PERMISSION;
        let mut shown = tool_call(&call);
        if is_question {
            shown["title"] = json!(what);
        }
        if subagent.is_some() {
            shown["title"] = json!(format!("Subagent: {}", shown["title"].as_str().unwrap_or(&what)));
        }
        shown["status"] = json!("pending");
        if let Some(fields) = shown.as_object_mut() {
            fields.remove("sessionUpdate");
        }
        let id = {
            let mut questions = self.questions.lock();
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            questions.insert(id, (request.session_id.clone(), request.id.clone()));
            id
        };
        let mut options = vec![
            json!({ "optionId": "once", "name": "Allow", "kind": "allow_once" }),
            json!({ "optionId": "reject", "name": "Don't allow", "kind": "reject_once" }),
        ];
        // A tool server asks about one thing it is about to do.
        if !is_question {
            options.insert(
                1,
                json!({ "optionId": "always", "name": "Always allow", "kind": "allow_always" }),
            );
        }
        send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": {
                "sessionId": request.session_id,
                "toolCall": shown,
                "options": options,
            },
        }));
    }

    fn answered(&self, runtime: &AgentRuntime, message: &Value) {
        let asked = message["id"].as_u64().and_then(|id| self.questions.lock().remove(&id));
        let Some((session, request)) = asked else {
            return;
        };
        let reply = match message["result"]["outcome"]["optionId"].as_str() {
            Some("once") => UserReply::Once,
            Some("always") => UserReply::Always,
            _ => UserReply::Reject,
        };
        runtime.reply(&session, &request, reply);
    }
}

fn not_open(id: &str) -> Failure {
    Failure(INVALID_PARAMS, format!("session is not open: {id}"))
}

fn tokens(usage: &Usage) -> u64 {
    usage.total_tokens.unwrap_or_else(|| {
        usage.input_tokens.unwrap_or_default() + usage.output_tokens.unwrap_or_default()
    })
}

fn chunk(kind: &str, text: &str) -> Value {
    json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } })
}

fn is_mcp(tool: &str) -> bool {
    tool.starts_with("mcp__")
}

/// A text as it appears inside JSON, without the quotes around it.
fn as_json(text: &str) -> String {
    json!(text).to_string().trim_matches('"').to_string()
}

fn tool_call(call: &Call) -> Value {
    let input = |key: &str| call.input[key].as_str().filter(|text| !text.is_empty());
    let kind = match call.name.as_str() {
        "read" | "read_file" | "lsp" => "read",
        "glob" | "grep" | "search_files" => "search",
        "write" | "write_file" | "edit" | "apply_patch" => "edit",
        "shell" | "bash" => "execute",
        "webfetch" | "websearch" => "fetch",
        "plan" | "todo" | "todowrite" => "think",
        _ => "other",
    };
    let about = ["path", "command", "pattern", "url", "query"].into_iter().find_map(input);
    let title = match about {
        // An app recognises its own tools by this name.
        _ if is_mcp(&call.name) => call.name.clone(),
        Some(command) if kind == "execute" => command.to_string(),
        Some(about) => format!("{} {about}", call.name),
        None => call.name.clone(),
    };
    let mut shown = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": call.id,
        "title": title,
        "kind": kind,
        "status": "in_progress",
        "rawInput": call.input,
        "_meta": { "toolName": call.name },
    });
    if let Some(path) = input("path") {
        shown["locations"] = json!([{ "path": path }]);
        let new = match call.name.as_str() {
            "edit" => input("new_string").or(Some("")),
            "write" | "write_file" => input("content").or(Some("")),
            _ => None,
        };
        if let Some(new) = new {
            shown["content"] = json!([{
                "type": "diff",
                "path": path,
                "oldText": input("old_string"),
                "newText": new,
            }]);
        }
    }
    shown
}

fn tool_result(id: &str, result: &Value) -> Value {
    let error = result["error"].as_str();
    let text = match error.or(result["text"].as_str()) {
        Some(text) => text.to_string(),
        None => result.to_string(),
    };
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": id,
        "status": if error.is_some() { "failed" } else { "completed" },
        "content": [{ "type": "content", "content": { "type": "text", "text": text } }],
    })
}

fn prompt_text(blocks: &Value) -> Result<String, Failure> {
    let blocks = blocks
        .as_array()
        .ok_or_else(|| Failure(INVALID_PARAMS, "prompt is missing".to_string()))?;
    let part = |value: &Value, key: &str| value[key].as_str().unwrap_or_default().to_string();
    let texts: Vec<String> = blocks
        .iter()
        .map(|block| match block["type"].as_str() {
            Some("image") => tool_images::keep(&part(block, "mimeType"), &part(block, "data")),
            Some("resource_link") => format!("[{}]({})", part(block, "name"), part(block, "uri")),
            Some("resource") => {
                let resource = &block["resource"];
                format!("{}:\n{}", part(resource, "uri"), part(resource, "text"))
            }
            _ => part(block, "text"),
        })
        .collect();
    Ok(texts.join("\n\n"))
}

fn servers(list: &Value) -> Result<BTreeMap<String, McpServerConfig>, Failure> {
    let pairs = |value: &Value| -> BTreeMap<String, String> {
        let pairs = value.as_array().into_iter().flatten().filter_map(|pair| {
            Some((pair["name"].as_str()?.to_string(), pair["value"].as_str()?.to_string()))
        });
        pairs.collect()
    };
    list.as_array()
        .into_iter()
        .flatten()
        .map(|server| {
            let name = text_of(server, "name")?.to_string();
            let config = match server["type"].as_str() {
                Some("http") => McpServerConfig {
                    transport: McpTransport::StreamableHttp,
                    url: Some(text_of(server, "url")?.to_string()),
                    headers: pairs(&server["headers"]),
                    ..Default::default()
                },
                None | Some("stdio") => McpServerConfig {
                    command: Some(text_of(server, "command")?.to_string()),
                    args: server["args"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|arg| arg.as_str().map(str::to_string))
                        .collect(),
                    env: pairs(&server["env"]),
                    ..Default::default()
                },
                Some(other) => {
                    let message = format!("{name}: Arachne has no {other} transport");
                    return Err(Failure(INVALID_PARAMS, message));
                }
            };
            Ok((name, config))
        })
        .collect()
}
