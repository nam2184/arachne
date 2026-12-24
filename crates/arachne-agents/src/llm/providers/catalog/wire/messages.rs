//! Anthropic Messages.

use serde_json::{json, Value};

use super::{Prompt, Reader, Turn};
use crate::llm::events::FinishReason;

pub(super) fn body(prompt: &Prompt) -> Value {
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
                    content.push(json!({ "type": "text", "text": assistant.text.trim_end() }));
                }
                content.extend(assistant.calls.iter().map(|call| {
                    json!({
                        "type": "tool_use",
                        "id": tool_id(&call.id),
                        "name": call.name,
                        "input": call.input,
                    })
                }));
                ("assistant", content)
            }
            Turn::Results(outputs) => {
                let content = outputs.iter().map(|output| {
                    json!({
                        "type": "tool_result",
                        "tool_use_id": tool_id(&output.id),
                        "content": content(prompt, &output.text),
                        "is_error": output.failed,
                    })
                });
                ("user", content.collect())
            }
        };
        // Results and what the user says next are one turn.
        match messages.last_mut() {
            Some(last) if last["role"] == role => {
                if let Some(list) = last["content"].as_array_mut() {
                    list.extend(content);
                }
            }
            _ => messages.push(json!({ "role": role, "content": content })),
        }
    }
    // The provider can then reuse the conversation up to the last two turns.
    let users = messages.iter_mut().rev().filter(|message| message["role"] == "user");
    for message in users.take(2) {
        if let Some(block) = message["content"].as_array_mut().and_then(|list| list.last_mut()) {
            block["cache_control"] = json!({ "type": "ephemeral" });
        }
    }

    let mut body = json!({
        "max_tokens": prompt.max_tokens.unwrap_or(8192),
        "messages": messages,
        "stream": true,
    });
    match prompt.to.anthropic_version_in_body {
        Some(version) => body["anthropic_version"] = json!(version),
        None => body["model"] = json!(prompt.to.model),
    }
    if !prompt.system.is_empty() {
        body["system"] = json!([{
            "type": "text",
            "text": prompt.system,
            "cache_control": { "type": "ephemeral" },
        }]);
    }
    if let Some(temperature) = prompt.temperature {
        body["temperature"] = json!(temperature);
    }
    if !prompt.tools.is_empty() {
        body["tools"] = prompt
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();
    }
    body
}

fn content(prompt: &Prompt, text: &str) -> Vec<Value> {
    // An empty text is refused.
    let mut parts = match text.trim().is_empty() {
        true => vec![json!({ "type": "text", "text": "(empty)" })],
        false => vec![json!({ "type": "text", "text": text })],
    };
    parts.extend(prompt.pictures(text).map(|picture| {
        json!({
            "type": "image",
            "source": { "type": "base64", "media_type": picture.mime, "data": picture.data },
        })
    }));
    parts
}

/// Ids from another provider may hold characters this one refuses.
pub(super) fn tool_id(id: &str) -> String {
    id.chars()
        .take(64)
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect()
}

pub(super) fn read(reader: &mut Reader, data: &Value) {
    let index = data["index"].as_u64().unwrap_or(0);
    let key = index.to_string();
    let mut usage = &data["usage"];
    match data["type"].as_str().unwrap_or_default() {
        "message_start" => usage = &data["message"]["usage"],
        "content_block_start" => {
            let block = &data["content_block"];
            match block["type"].as_str().unwrap_or_default() {
                "text" => reader.text(block["text"].as_str().unwrap_or_default()),
                "tool_use" => reader.call(&key, block["id"].as_str(), block["name"].as_str(), ""),
                "thinking" => {
                    let mut kept = json!({ "type": "thinking", "thinking": "", "signature": "" });
                    let text = block["thinking"].as_str().unwrap_or_default();
                    kept["thinking"] = json!(text);
                    reader.keep.push(kept);
                    reader.reasoning(text);
                }
                "redacted_thinking" => reader
                    .keep
                    .push(json!({ "type": "redacted_thinking", "data": block["data"] })),
                _ => {}
            }
        }
        "content_block_delta" => {
            let delta = &data["delta"];
            let part = |name: &str| delta[name].as_str().unwrap_or_default();
            match part("type") {
                "text_delta" => reader.text(part("text")),
                "input_json_delta" => reader.call(&key, None, None, part("partial_json")),
                "thinking_delta" => {
                    append(reader, "thinking", part("thinking"));
                    reader.reasoning(part("thinking"));
                }
                "signature_delta" => append(reader, "signature", part("signature")),
                _ => {}
            }
        }
        "content_block_stop" => {
            reader.close_text();
            reader.end_call(&key);
        }
        "message_delta" => {
            if let Some(reason) = data["delta"]["stop_reason"].as_str() {
                reader.finish = Some(match reason {
                    "end_turn" | "stop_sequence" | "pause_turn" => FinishReason::Stop,
                    "tool_use" => FinishReason::ToolCalls,
                    "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
                    "refusal" => FinishReason::ContentFilter,
                    _ => FinishReason::Unknown,
                });
            }
        }
        "message_stop" => {
            reader.complete = true;
            // A provider that does not sign its thinking cannot check it either.
            reader
                .keep
                .retain(|block| block["type"] != "thinking" || block["signature"] != "");
        }
        _ => {}
    }
    if usage.is_object() {
        let number = |name: &str| usage[name].as_u64();
        let (read, write) = (
            number("cache_read_input_tokens"),
            number("cache_creation_input_tokens"),
        );
        // Anthropic counts cached tokens beside the others, the rest of Arachne inside.
        let input = number("input_tokens")
            .filter(|input| *input > 0 || read.is_some())
            .map(|input| input + read.unwrap_or(0) + write.unwrap_or(0));
        let count = reader.count(input, number("output_tokens"));
        count.cache_read_input_tokens = read.or(count.cache_read_input_tokens);
        count.cache_write_input_tokens = write.or(count.cache_write_input_tokens);
    }
}

fn append(reader: &mut Reader, field: &str, text: &str) {
    if let Some(block) = reader.keep.last_mut() {
        let whole = format!("{}{text}", block[field].as_str().unwrap_or_default());
        block[field] = json!(whole);
    }
}
