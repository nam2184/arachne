//! Amazon Bedrock Converse, which streams in Amazon's binary format.

use serde_json::{json, Value};

use super::messages::tool_id;
use super::{Prompt, Reader, Turn};
use crate::llm::events::FinishReason;

pub(super) fn body(prompt: &Prompt) -> Value {
    let caches = prompt.is_claude() || prompt.to.model.contains("nova");
    let cache_point = json!({ "cachePoint": { "type": "default" } });
    let mut messages: Vec<Value> = Vec::new();
    for turn in &prompt.turns {
        let (role, content) = match turn {
            Turn::User(text) => ("user", content(prompt, text)),
            Turn::Assistant(assistant) => {
                let mut content = match prompt.recall(assistant) {
                    Some(Value::Array(thinking)) => thinking,
                    _ => Vec::new(),
                };
                if !assistant.text.trim().is_empty() {
                    content.push(json!({ "text": assistant.text.trim_end() }));
                }
                content.extend(assistant.calls.iter().map(|call| {
                    json!({ "toolUse": {
                        "toolUseId": tool_id(&call.id),
                        "name": call.name,
                        "input": call.input,
                    }})
                }));
                ("assistant", content)
            }
            Turn::Results(outputs) => {
                let content = outputs.iter().map(|output| {
                    json!({ "toolResult": {
                        "toolUseId": tool_id(&output.id),
                        "content": content(prompt, &output.text),
                        "status": if output.failed { "error" } else { "success" },
                    }})
                });
                ("user", content.collect())
            }
        };
        match messages.last_mut() {
            Some(last) if last["role"] == role => {
                if let Some(list) = last["content"].as_array_mut() {
                    list.extend(content);
                }
            }
            _ => messages.push(json!({ "role": role, "content": content })),
        }
    }
    if caches {
        if let Some(list) = messages.last_mut().and_then(|last| last["content"].as_array_mut()) {
            list.push(cache_point.clone());
        }
    }
    let mut body = json!({ "messages": messages });
    if !prompt.system.is_empty() {
        let mut system = vec![json!({ "text": prompt.system })];
        if caches {
            system.push(cache_point);
        }
        body["system"] = json!(system);
    }
    if !prompt.tools.is_empty() {
        let tools: Vec<Value> = prompt
            .tools
            .iter()
            .map(|tool| {
                json!({ "toolSpec": {
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": { "json": tool.parameters },
                }})
            })
            .collect();
        body["toolConfig"] = json!({ "tools": tools });
    }
    let mut config = json!({});
    if let Some(limit) = prompt.max_tokens {
        config["maxTokens"] = json!(limit);
    }
    if let Some(temperature) = prompt.temperature {
        config["temperature"] = json!(temperature);
    }
    body["inferenceConfig"] = config;
    body
}

fn content(prompt: &Prompt, text: &str) -> Vec<Value> {
    // An empty text is refused.
    let mut parts = match text.trim().is_empty() {
        true => vec![json!({ "text": "(empty)" })],
        false => vec![json!({ "text": text })],
    };
    parts.extend(prompt.pictures(text).map(|picture| {
        let format = picture.mime.trim_start_matches("image/");
        json!({ "image": { "format": format, "source": { "bytes": picture.data } } })
    }));
    parts
}

pub(super) fn read(reader: &mut Reader, name: &str, data: &Value) -> Result<(), String> {
    let index = data["contentBlockIndex"].as_u64().unwrap_or(0);
    let key = index.to_string();
    match name {
        "contentBlockStart" => {
            let tool = &data["start"]["toolUse"];
            if tool.is_object() {
                reader.call(&key, tool["toolUseId"].as_str(), tool["name"].as_str(), "");
            }
        }
        "contentBlockDelta" => {
            let delta = &data["delta"];
            if let Some(text) = delta["text"].as_str() {
                reader.text(text);
            }
            if let Some(input) = delta["toolUse"]["input"].as_str() {
                reader.call(&key, None, None, input);
            }
            let thought = &delta["reasoningContent"];
            if thought.is_object() {
                keep_thought(reader, index, thought);
                reader.reasoning(thought["text"].as_str().unwrap_or_default());
            }
        }
        "contentBlockStop" => {
            reader.close_text();
            reader.end_call(&key);
        }
        "messageStop" => {
            reader.complete = true;
            reader.finish = Some(match data["stopReason"].as_str().unwrap_or_default() {
                "end_turn" | "stop_sequence" => FinishReason::Stop,
                "tool_use" => FinishReason::ToolCalls,
                "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
                "guardrail_intervened" | "content_filtered" => FinishReason::ContentFilter,
                _ => FinishReason::Unknown,
            });
            for block in &mut reader.keep {
                if let Some(fields) = block.as_object_mut() {
                    fields.remove("index");
                }
            }
        }
        "metadata" => {
            let usage = &data["usage"];
            let number = |name: &str| usage[name].as_u64();
            let (read, write) = (
                number("cacheReadInputTokens"),
                number("cacheWriteInputTokens"),
            );
            let input = number("inputTokens")
                .map(|input| input + read.unwrap_or(0) + write.unwrap_or(0));
            let count = reader.count(input, number("outputTokens"));
            count.cache_read_input_tokens = read;
            count.cache_write_input_tokens = write;
        }
        "messageStart" => {}
        _ if name.ends_with("Exception") => {
            let message = data["message"].as_str().or(data["Message"].as_str());
            return Err(message.unwrap_or(name).to_string());
        }
        _ => {}
    }
    Ok(())
}

fn keep_thought(reader: &mut Reader, index: u64, thought: &Value) {
    if !reader.keep.last().is_some_and(|block| block["index"] == index) {
        reader.keep.push(json!({ "index": index, "reasoningContent": {} }));
    }
    let Some(block) = reader.keep.last_mut() else {
        return;
    };
    let content = &mut block["reasoningContent"];
    if !thought["redactedContent"].is_null() {
        content["redactedContent"] = thought["redactedContent"].clone();
        return;
    }
    for field in ["text", "signature"] {
        if let Some(more) = thought[field].as_str() {
            let before = content["reasoningText"][field].as_str().unwrap_or_default();
            let whole = format!("{before}{more}");
            content["reasoningText"][field] = json!(whole);
        }
    }
}

/// Cuts Amazon's `vnd.amazon.eventstream` into messages.
#[derive(Default)]
pub(in super::super) struct Frames {
    waiting: Vec<u8>,
}

impl Frames {
    pub fn push(&mut self, bytes: &[u8]) {
        self.waiting.extend_from_slice(bytes);
    }

    /// The next message: its name and its JSON.
    pub fn next(&mut self) -> Result<Option<(String, Value)>, String> {
        let broken = || "Amazon Bedrock sent a damaged message".to_string();
        let number = |bytes: &[u8]| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if self.waiting.len() < 12 {
            return Ok(None);
        }
        let total = number(&self.waiting) as usize;
        let head = number(&self.waiting[4..]) as usize;
        // 12 bytes in front, 4 behind. Amazon's own limit is 16 MB.
        if !(head + 16..=16 << 20).contains(&total) {
            return Err(broken());
        }
        if self.waiting.len() < total {
            return Ok(None);
        }
        let frame: Vec<u8> = self.waiting.drain(..total).collect();
        let name = event_name(&frame[12..12 + head]).ok_or_else(broken)?;
        let payload = &frame[12 + head..total - 4];
        let data = match payload.is_empty() {
            true => Value::Null,
            false => serde_json::from_slice(payload).map_err(|_| broken())?,
        };
        Ok(Some((name, data)))
    }
}

fn event_name(mut head: &[u8]) -> Option<String> {
    let mut take = |count: usize| -> Option<&[u8]> {
        let (part, rest) = (head.get(..count)?, head.get(count..)?);
        head = rest;
        Some(part)
    };
    let mut found = None;
    while let Some(length) = take(1) {
        let name = take(length[0] as usize)?.to_vec();
        let size = match take(1)?[0] {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 | 8 => 8,
            6 | 7 => {
                let size = take(2)?;
                u16::from_be_bytes([size[0], size[1]]) as usize
            }
            9 => 16,
            _ => return None,
        };
        let value = take(size)?;
        if name == b":event-type" || name == b":exception-type" || name == b":error-code" {
            found = Some(String::from_utf8_lossy(value).into_owned());
        }
    }
    found.or(Some(String::new()))
}
