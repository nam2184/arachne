//! The protocols. Each file writes a request body and reads its stream back.

mod bedrock;
mod chat;
mod gemini;
mod messages;
mod quick;
mod responses;
mod schema;

use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;

use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use super::connect::{Connection, Protocol};
use super::ModelEntry;
use crate::llm::events::{FinishReason, LlmEvent, ToolDefinition, Usage};
use crate::llm::request::{ContentPart, LlmRequest};

pub(super) use bedrock::Frames;

/// A request in the shape all protocols share: turns alternate, and every tool
/// call is followed by exactly one result.
pub(super) struct Prompt<'a> {
    pub provider: &'a str,
    pub to: &'a Connection,
    pub entry: Option<&'a ModelEntry>,
    pub system: String,
    pub turns: Vec<Turn>,
    pub tools: Vec<ToolDefinition>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f32>,
    pub session: Option<String>,
    /// The newest pictures, by the mark that stands for them in the text.
    /// Older ones stay behind as their mark: they cost much and help little.
    pictures: HashMap<String, Picture>,
}

pub(super) struct Picture {
    pub mime: &'static str,
    /// Base64.
    pub data: String,
}

const MOST_PICTURES: usize = 6;

#[derive(Debug, PartialEq)]
pub(super) enum Turn {
    User(String),
    Assistant(Assistant),
    Results(Vec<ToolOutput>),
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Assistant {
    pub reasoning: String,
    pub text: String,
    pub calls: Vec<Call>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Call {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, PartialEq)]
pub(super) struct ToolOutput {
    pub id: String,
    pub name: String,
    pub text: String,
    pub failed: bool,
}

impl<'a> Prompt<'a> {
    pub fn new(
        provider: &'a str,
        to: &'a Connection,
        entry: Option<&'a ModelEntry>,
        request: &LlmRequest,
    ) -> Self {
        let mut system = request.system.clone();
        let mut turns = Vec::new();
        for message in &request.messages {
            let text = || -> String {
                let parts = message.content.iter().filter_map(ContentPart::as_prompt_text);
                parts.collect::<Vec<_>>().join("\n")
            };
            match message.role.as_str() {
                // Most providers accept instructions only at the start.
                "system" => system.push(text()),
                "assistant" => push_assistant(&mut turns, &message.content),
                "tool" => push_assistant(&mut turns, &message.content),
                _ => push_user(&mut turns, text()),
            }
        }
        if request.tools.is_empty() {
            turns = without_tools(turns);
        }
        // A conversation starts and ends with the user or a tool.
        if matches!(turns.first(), Some(Turn::Assistant(_)) | None) {
            turns.insert(0, Turn::User("Continue.".to_string()));
        }
        if matches!(turns.last(), Some(Turn::Assistant(_))) {
            turns.push(Turn::User("Continue.".to_string()));
        }
        system.retain(|part| !part.trim().is_empty());
        let mut pictures = HashMap::new();
        if entry.is_some_and(|entry| entry.sees) {
            let texts = turns.iter().rev().flat_map(|turn| match turn {
                Turn::User(text) => vec![text.as_str()],
                Turn::Results(outputs) => outputs.iter().map(|output| &*output.text).collect(),
                Turn::Assistant(_) => Vec::new(),
            });
            let marks = texts.flat_map(crate::tool_images::marks);
            for mark in marks.take(MOST_PICTURES) {
                if let Some((mime, data)) = crate::tool_images::load(mark) {
                    pictures.insert(mark.to_string(), Picture { mime, data });
                }
            }
        }
        let rules = schema::Rules::of(to.protocol, &to.model);
        Self {
            provider,
            to,
            entry,
            system: system.join("\n\n"),
            turns,
            tools: request
                .tools
                .iter()
                .map(|tool| ToolDefinition {
                    parameters: rules.clean(&tool.parameters),
                    ..tool.clone()
                })
                .collect(),
            max_tokens: request.max_tokens.map(|wanted| {
                let limit = entry.map_or(32_000, ModelEntry::answer_limit);
                u64::from(wanted).min(limit as u64)
            }),
            temperature: request.temperature,
            session: request.session_id.clone(),
            pictures,
        }
    }

    /// The request for a quick answer, or `None` when the model has no such setting.
    pub fn quick_body(&self) -> Option<Value> {
        let mut body = self.body();
        quick::ask(self, &mut body).then_some(body)
    }

    pub fn body(&self) -> Value {
        match self.to.protocol {
            Protocol::Chat | Protocol::Watsonx | Protocol::SapOrchestration => chat::body(self),
            Protocol::Responses => responses::body(self),
            Protocol::Messages => messages::body(self),
            Protocol::Gemini => gemini::body(self),
            Protocol::Converse => bedrock::body(self),
        }
    }

    /// What this model said around a tool call that only it can read.
    fn recall(&self, assistant: &Assistant) -> Option<Value> {
        let first = assistant.calls.first()?;
        let key = memory_key(self.provider, &self.to.model, &first.id);
        memory().lock().values.get(&key).cloned()
    }

    fn pictures<'b>(&'b self, text: &'b str) -> impl Iterator<Item = &'b Picture> {
        crate::tool_images::marks(text).filter_map(|mark| self.pictures.get(mark))
    }

    fn reasons(&self) -> bool {
        self.entry.is_some_and(|entry| entry.reasoning)
    }

    fn is_claude(&self) -> bool {
        self.to.model.to_lowercase().contains("claude")
    }
}

fn push_user(turns: &mut Vec<Turn>, text: String) {
    if text.trim().is_empty() {
        return;
    }
    match turns.last_mut() {
        Some(Turn::User(before)) => {
            before.push_str("\n\n");
            before.push_str(&text);
        }
        _ => turns.push(Turn::User(text)),
    }
}

/// Arachne keeps a step's tool results inside the assistant message. The
/// protocols want them in the turn after it.
fn push_assistant(turns: &mut Vec<Turn>, parts: &[ContentPart]) {
    let mut now = Assistant::default();
    let mut results: Vec<ToolOutput> = Vec::new();
    let mut notes = Vec::new();
    for part in parts {
        if !results.is_empty() && !matches!(part, ContentPart::ToolResult { .. }) {
            close(turns, std::mem::take(&mut now), std::mem::take(&mut results));
        }
        match part {
            ContentPart::Text { text } => now.text.push_str(text),
            ContentPart::Reasoning { text } => now.reasoning.push_str(text),
            ContentPart::ToolCall { id, name, input } => now.calls.push(Call {
                id: id.clone(),
                name: name.clone(),
                input: if input.is_object() { input.clone() } else { json!({}) },
            }),
            ContentPart::ToolResult { id, name, result } => {
                let (text, failed) = result_text(result);
                if now.calls.iter().any(|call| call.id == *id) {
                    results.push(ToolOutput {
                        id: id.clone(),
                        name: name.clone(),
                        text,
                        failed,
                    });
                } else if let Some(Turn::Results(before)) = turns.last_mut() {
                    // A separate `tool` message with one more result.
                    match before.iter_mut().find(|output| output.id == *id) {
                        Some(output) => {
                            output.text = text;
                            output.failed = failed;
                        }
                        None => notes.push(format!("{name}: {text}")),
                    }
                } else {
                    // The model wrote a call as text, and this says so.
                    notes.push(format!("{name}: {text}"));
                }
            }
        }
    }
    close(turns, now, results);
    push_user(turns, notes.join("\n"));
}

fn close(turns: &mut Vec<Turn>, assistant: Assistant, mut results: Vec<ToolOutput>) {
    if assistant.text.trim().is_empty() && assistant.calls.is_empty() {
        return;
    }
    // A call without a result was cut off. Providers refuse to go on without one.
    let ordered: Vec<ToolOutput> = assistant
        .calls
        .iter()
        .map(|call| {
            match results.iter().position(|output| output.id == call.id) {
                Some(index) => results.swap_remove(index),
                None => ToolOutput {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    text: "This tool call was interrupted before it finished.".to_string(),
                    failed: true,
                },
            }
        })
        .collect();
    match turns.last_mut() {
        Some(Turn::Assistant(before)) if before.calls.is_empty() => {
            before.reasoning.push_str(&assistant.reasoning);
            if !before.text.is_empty() && !assistant.text.is_empty() {
                before.text.push_str("\n\n");
            }
            before.text.push_str(&assistant.text);
            before.calls = assistant.calls;
        }
        _ => turns.push(Turn::Assistant(assistant)),
    }
    if !ordered.is_empty() {
        turns.push(Turn::Results(ordered));
    }
}

fn result_text(result: &Value) -> (String, bool) {
    if let Value::String(text) = result {
        return (text.clone(), false);
    }
    if let Some(fields) = result.as_object().filter(|fields| fields.len() == 1) {
        if let Some(text) = fields.get("text").and_then(Value::as_str) {
            return (text.to_string(), false);
        }
        if let Some(text) = fields.get("error").and_then(Value::as_str) {
            return (text.to_string(), true);
        }
    }
    let failed = result.get("error").is_some_and(|error| !error.is_null());
    (result.to_string(), failed)
}

/// Providers reject tool turns in a request that offers no tools, such as the
/// one that summarizes a conversation.
fn without_tools(turns: Vec<Turn>) -> Vec<Turn> {
    let mut plain = Vec::new();
    for turn in turns {
        match turn {
            Turn::User(text) => push_user(&mut plain, text),
            Turn::Assistant(assistant) => {
                let mut text = assistant.text;
                for call in assistant.calls {
                    text.push_str(&format!("\n[Used {}: {}]", call.name, call.input));
                }
                plain.push(Turn::Assistant(Assistant {
                    text,
                    ..Assistant::default()
                }));
            }
            Turn::Results(outputs) => {
                for output in outputs {
                    push_user(&mut plain, format!("[{} returned]\n{}", output.name, output.text));
                }
            }
        }
    }
    plain
}

/// Signed thinking and similar values that a provider wants back unchanged
/// with the tool result. Arachne's messages have no place for them, so they
/// live here while the process does. Without them a conversation still goes on;
/// the model only thinks afresh.
#[derive(Default)]
struct Memory {
    values: HashMap<String, Value>,
    order: VecDeque<String>,
}

impl Memory {
    const LIMIT: usize = 2048;

    fn put(&mut self, key: String, value: Value) {
        if self.values.insert(key.clone(), value).is_none() {
            self.order.push_back(key);
        }
        if self.order.len() > Self::LIMIT {
            if let Some(oldest) = self.order.pop_front() {
                self.values.remove(&oldest);
            }
        }
    }
}

fn memory() -> &'static Mutex<Memory> {
    static MEMORY: OnceLock<Mutex<Memory>> = OnceLock::new();
    MEMORY.get_or_init(Default::default)
}

fn memory_key(provider: &str, model: &str, call: &str) -> String {
    format!("{provider}\n{model}\n{call}")
}

/// Reads one response and turns it into Arachne's events.
pub(super) struct Reader {
    protocol: Protocol,
    provider: String,
    model: String,
    events: Vec<LlmEvent>,
    text_open: bool,
    reasoning_open: bool,
    segment: u32,
    calls: Vec<OpenCall>,
    call_ids: Vec<String>,
    /// Kept for the next request, in the protocol's own format.
    keep: Vec<Value>,
    finish: Option<FinishReason>,
    usage: Option<Usage>,
    /// The provider said that this is the end.
    pub complete: bool,
}

struct OpenCall {
    key: String,
    id: String,
    name: String,
    arguments: String,
    started: bool,
}

impl Reader {
    pub fn new(prompt: &Prompt) -> Self {
        Self {
            protocol: prompt.to.protocol,
            provider: prompt.provider.to_string(),
            model: prompt.to.model.clone(),
            events: Vec::new(),
            text_open: false,
            reasoning_open: false,
            segment: 0,
            calls: Vec::new(),
            call_ids: Vec::new(),
            keep: Vec::new(),
            finish: None,
            usage: None,
            complete: false,
        }
    }

    /// Takes one message from the provider. An error ends the answer.
    pub fn read(&mut self, name: &str, data: &Value) -> Result<(), String> {
        let refused = &data["error"];
        if !refused.is_null() && self.protocol != Protocol::Responses {
            return Err(crate::llm::providers::error_parsing::parse_provider_error_body(
                &json!({ "error": refused }).to_string(),
            )
            .message);
        }
        match self.protocol {
            Protocol::Chat | Protocol::Watsonx => chat::read(self, data),
            Protocol::SapOrchestration => chat::read(self, &data["final_result"]),
            Protocol::Responses => responses::read(self, data)?,
            Protocol::Messages => messages::read(self, data),
            Protocol::Gemini => gemini::read(self, data)?,
            Protocol::Converse => bedrock::read(self, name, data)?,
        }
        Ok(())
    }

    pub fn take(&mut self) -> Vec<LlmEvent> {
        std::mem::take(&mut self.events)
    }

    /// Ends the answer once the stream is over.
    pub fn end(&mut self) -> Result<(), String> {
        if !self.complete && self.finish.is_none() {
            return Err("The provider ended the connection before the answer was complete".into());
        }
        self.close_text();
        while !self.calls.is_empty() {
            self.finish_call(0);
        }
        if !self.keep.is_empty() {
            if let Some(first) = self.call_ids.first() {
                let key = memory_key(&self.provider, &self.model, first);
                let kept = std::mem::take(&mut self.keep);
                memory().lock().put(key, Value::Array(kept));
            }
        }
        let reason = match self.finish {
            _ if !self.call_ids.is_empty() => FinishReason::ToolCalls,
            Some(reason) => reason,
            None => FinishReason::Stop,
        };
        let usage = self.usage;
        self.events.push(LlmEvent::Finish { reason, usage });
        Ok(())
    }

    fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.reasoning_open {
            self.close_text();
        }
        if !self.text_open {
            self.text_open = true;
            self.segment += 1;
            let id = format!("text-{}", self.segment);
            self.events.push(LlmEvent::TextStart { id });
        }
        self.events.push(LlmEvent::TextDelta {
            id: format!("text-{}", self.segment),
            text: text.to_string(),
        });
    }

    fn reasoning(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.text_open {
            self.close_text();
        }
        if !self.reasoning_open {
            self.reasoning_open = true;
            self.segment += 1;
            let id = format!("reasoning-{}", self.segment);
            self.events.push(LlmEvent::ReasoningStart { id });
        }
        self.events.push(LlmEvent::ReasoningDelta {
            id: format!("reasoning-{}", self.segment),
            text: text.to_string(),
        });
    }

    fn close_text(&mut self) {
        if std::mem::take(&mut self.text_open) {
            let id = format!("text-{}", self.segment);
            self.events.push(LlmEvent::TextEnd { id });
        }
        if std::mem::take(&mut self.reasoning_open) {
            let id = format!("reasoning-{}", self.segment);
            self.events.push(LlmEvent::ReasoningEnd { id });
        }
    }

    /// Adds to a tool call. The parts of its name and arguments may come in
    /// any number of pieces.
    fn call(&mut self, key: &str, id: Option<&str>, name: Option<&str>, arguments: &str) {
        self.close_text();
        let index = match self.calls.iter().position(|call| call.key == key) {
            Some(index) => index,
            None => {
                self.calls.push(OpenCall {
                    key: key.to_string(),
                    id: String::new(),
                    name: String::new(),
                    arguments: String::new(),
                    started: false,
                });
                self.calls.len() - 1
            }
        };
        let call = &mut self.calls[index];
        if let (Some(id), true) = (id.filter(|id| !id.is_empty()), call.id.is_empty()) {
            call.id = id.to_string();
        }
        if let (Some(name), true) = (name, call.name.is_empty()) {
            call.name = name.to_string();
        }
        call.arguments.push_str(arguments);
        if !call.started && !call.name.is_empty() {
            call.started = true;
            if call.id.is_empty() {
                call.id = format!("call_{}", uuid::Uuid::new_v4().simple());
            }
            self.events.push(LlmEvent::ToolInputStart {
                id: call.id.clone(),
                name: call.name.clone(),
            });
        }
        if call.started && !arguments.is_empty() {
            self.events.push(LlmEvent::ToolInputDelta {
                id: call.id.clone(),
                name: call.name.clone(),
                text: arguments.to_string(),
            });
        }
    }

    fn end_call(&mut self, key: &str) {
        if let Some(index) = self.calls.iter().position(|call| call.key == key) {
            self.finish_call(index);
        }
    }

    fn finish_call(&mut self, index: usize) {
        let call = self.calls.remove(index);
        if !call.started {
            return;
        }
        let arguments = call.arguments.trim();
        let input = match serde_json::from_str::<Value>(arguments) {
            Ok(input @ Value::Object(_)) => input,
            // Some models encode the object twice.
            Ok(Value::String(inner)) => {
                serde_json::from_str(&inner).unwrap_or_else(|_| json!({ "invalid_json": inner }))
            }
            Ok(Value::Null) => json!({}),
            _ if arguments.is_empty() => json!({}),
            // The tool answers that its fields are missing, and the model sees
            // what it wrote.
            _ => json!({ "invalid_json": arguments }),
        };
        self.events.push(LlmEvent::ToolInputEnd {
            id: call.id.clone(),
            name: call.name.clone(),
        });
        self.call_ids.push(call.id.clone());
        self.events.push(LlmEvent::ToolCall {
            id: call.id,
            name: call.name,
            input,
            provider_executed: Some(false),
        });
    }

    fn count(&mut self, input: Option<u64>, output: Option<u64>) -> &mut Usage {
        let usage = self.usage.get_or_insert_with(Usage::default);
        usage.input_tokens = input.or(usage.input_tokens);
        usage.output_tokens = output.or(usage.output_tokens);
        usage.total_tokens = match (usage.input_tokens, usage.output_tokens) {
            (None, None) => None,
            (input, output) => Some(input.unwrap_or(0) + output.unwrap_or(0)),
        };
        usage
    }
}

/// Builds an object without the keys that have no value.
fn object(fields: impl IntoIterator<Item = (&'static str, Option<Value>)>) -> Map<String, Value> {
    fields
        .into_iter()
        .filter_map(|(name, value)| Some((name.to_string(), value?)))
        .collect()
}

#[cfg(test)]
mod tests;
