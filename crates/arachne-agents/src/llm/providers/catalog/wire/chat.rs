//! OpenAI Chat Completions and the services that wrap it.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::super::connect::Protocol;
use super::{object, Prompt, Reader, Turn};
use crate::llm::events::FinishReason;

/// Thinking arrives under one of these names.
const REASONING: [&str; 4] = ["reasoning_content", "reasoning", "thinking", "reasoning_text"];

pub(super) fn body(prompt: &Prompt) -> Value {
    let model = prompt.to.model.to_lowercase();
    let mistral = ["mistral", "devstral", "codestral", "pixtral", "mixtral"]
        .iter()
        .any(|family| model.contains(family));
    let call_id = |id: &str| -> String {
        if mistral {
            short_id(id)
        } else if model.contains("claude") {
            id.replace(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-', "_")
        } else {
            id.to_string()
        }
    };
    let deepseek = model.contains("deepseek") || prompt.provider == "deepseek";
    let field = match prompt.entry.and_then(|entry| entry.interleaved.as_deref()) {
        Some("reasoning_details") => None,
        None if deepseek => Some("reasoning_content"),
        field => field,
    };

    let mut messages = Vec::new();
    if !prompt.system.is_empty() {
        messages.push(json!({ "role": "system", "content": prompt.system }));
    }
    for turn in &prompt.turns {
        match turn {
            Turn::User(text) => {
                if mistral && messages.last().is_some_and(|last| last["role"] == "tool") {
                    messages.push(json!({ "role": "assistant", "content": "Done." }));
                }
                let images = images(prompt, text);
                messages.push(match images.is_empty() {
                    true => json!({ "role": "user", "content": text }),
                    false => {
                        let mut content = vec![json!({ "type": "text", "text": text })];
                        content.extend(images);
                        json!({ "role": "user", "content": content })
                    }
                });
            }
            Turn::Assistant(assistant) => {
                let kept = prompt.recall(assistant);
                let kept = kept.as_ref().map_or(&Value::Null, |kept| &kept[0]);
                let mut message = Map::new();
                message.insert("role".into(), json!("assistant"));
                let content = match assistant.text.is_empty() {
                    true if mistral || prompt.to.trusted => json!(""),
                    true => Value::Null,
                    false => json!(assistant.text),
                };
                message.insert("content".into(), content);
                if !assistant.calls.is_empty() {
                    let calls = assistant.calls.iter().map(|call| {
                        let mut value = json!({
                            "id": call_id(&call.id),
                            "type": "function",
                            "function": { "name": call.name, "arguments": call.input.to_string() },
                        });
                        let extra = &kept["extra_content"][&call.id];
                        if !extra.is_null() {
                            value["extra_content"] = extra.clone();
                        }
                        value
                    });
                    message.insert("tool_calls".into(), calls.collect());
                }
                // Models that think between tool calls refuse to go on without it.
                if let Some(field) = field {
                    message.insert(field.to_string(), json!(assistant.reasoning));
                }
                for name in ["reasoning_details", "reasoning_opaque"] {
                    if !kept[name].is_null() {
                        message.insert(name.to_string(), kept[name].clone());
                    }
                }
                messages.push(Value::Object(message));
            }
            Turn::Results(outputs) => {
                messages.extend(outputs.iter().map(|output| {
                    json!({
                        "role": "tool",
                        "tool_call_id": call_id(&output.id),
                        "content": output.text,
                    })
                }));
                // Only the user may show pictures here.
                let shown: Vec<Value> = outputs
                    .iter()
                    .flat_map(|output| images(prompt, &output.text))
                    .collect();
                if !shown.is_empty() {
                    if mistral {
                        messages.push(json!({ "role": "assistant", "content": "Done." }));
                    }
                    messages.push(json!({ "role": "user", "content": shown }));
                }
            }
        }
    }
    if prompt.is_claude() && ["openrouter", "databricks", "vercel"].contains(&prompt.provider) {
        mark_cache(&mut messages);
    }

    let tools: Vec<Value> = prompt
        .tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                },
            })
        })
        .collect();
    let tools = (!tools.is_empty()).then(|| json!(tools));
    let limit = prompt.max_tokens.map(|limit| json!(limit));
    let new_limit = uses_completion_limit(prompt.provider, &model);
    let limits = [
        ("max_tokens", limit.clone().filter(|_| !new_limit)),
        ("max_completion_tokens", limit.filter(|_| new_limit)),
        ("temperature", prompt.temperature.map(|value| json!(value))),
    ];
    let usage = json!({ "include_usage": true });

    if prompt.to.protocol == Protocol::SapOrchestration {
        let mut parameters = object(limits);
        parameters.insert("stream_options".into(), usage);
        let template = json!({ "template": messages, "tools": tools.unwrap_or(json!([])) });
        return json!({
            "config": {
                "stream": { "enabled": true },
                "modules": { "prompt_templating": {
                    "prompt": without_placeholders(template),
                    "model": {
                        "name": prompt.to.model,
                        "version": "latest",
                        "params": parameters,
                    },
                }},
            },
            "placeholder_values": {},
            "messages_history": [],
        });
    }
    let mut body = object(limits);
    body.insert("messages".into(), json!(messages));
    if let Some(tools) = tools {
        body.insert("tools".into(), tools);
    }
    if prompt.to.protocol == Protocol::Watsonx {
        body.insert("model_id".into(), json!(prompt.to.model));
        body.insert("project_id".into(), json!(prompt.to.watsonx_project));
        return Value::Object(body);
    }
    body.insert("model".into(), json!(prompt.to.model));
    body.insert("stream".into(), json!(true));
    // Mistral always sends the counts and refuses the option.
    if prompt.provider != "mistral" && !prompt.to.url.ends_with(":streamRawPredict") {
        body.insert("stream_options".into(), usage);
    }
    Value::Object(body)
}

fn images(prompt: &Prompt, text: &str) -> Vec<Value> {
    prompt
        .pictures(text)
        .map(|picture| {
            let url = format!("data:{};base64,{}", picture.mime, picture.data);
            json!({ "type": "image_url", "image_url": { "url": url } })
        })
        .collect()
}

/// OpenAI's reasoning models refuse the older name, most others know only it.
fn uses_completion_limit(provider: &str, model: &str) -> bool {
    let name = model.rsplit('/').next().unwrap_or(model);
    provider == "openai"
        || provider == "azure"
        || ["gpt-5", "gpt-6", "o1", "o3", "o4"]
            .iter()
            .any(|family| name.starts_with(family))
}

/// Mistral accepts only ids of nine letters and digits.
fn short_id(id: &str) -> String {
    if id.len() == 9 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return id.to_string();
    }
    let hash = Sha256::digest(id);
    let letters = b"abcdefghijklmnopqrstuvwxyz0123456789";
    hash.iter()
        .take(9)
        .map(|byte| letters[*byte as usize % letters.len()] as char)
        .collect()
}

/// Claude reuses the conversation so far only when the request marks it.
fn mark_cache(messages: &mut [Value]) {
    let last = messages.len().saturating_sub(1);
    for index in [0, last] {
        let content = &mut messages[index]["content"];
        if let Some(text) = content.as_str().filter(|text| !text.is_empty()) {
            *content = json!([{
                "type": "text",
                "text": text,
                "cache_control": { "type": "ephemeral" },
            }]);
        }
    }
}

/// SAP fills in `{{ name }}` in every message, also in the user's code.
fn without_placeholders(value: Value) -> Value {
    match value {
        Value::String(text) => {
            let mut safe = text;
            for mark in ["{{", "{%", "{#"] {
                let split = format!("{{\u{200b}{}", &mark[1..]);
                safe = safe.replace(mark, &split);
            }
            Value::String(safe)
        }
        Value::Array(items) => items.into_iter().map(without_placeholders).collect(),
        Value::Object(fields) => fields
            .into_iter()
            .map(|(name, value)| (name, without_placeholders(value)))
            .collect::<Map<_, _>>()
            .into(),
        other => other,
    }
}

pub(super) fn read(reader: &mut Reader, data: &Value) {
    let usage = [&data["usage"], &data["x_groq"]["usage"]]
        .into_iter()
        .find(|usage| usage.is_object());
    if let Some(usage) = usage {
        let input = usage["prompt_tokens"].as_u64();
        let output = usage["completion_tokens"].as_u64();
        let count = reader.count(input, output);
        count.cache_read_input_tokens = usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .or(usage["prompt_cache_hit_tokens"].as_u64());
        count.reasoning_tokens = usage["completion_tokens_details"]["reasoning_tokens"].as_u64();
    }
    let choice = &data["choices"][0];
    let clean = |text: &str| -> String {
        match reader.protocol {
            Protocol::SapOrchestration => text.replace('\u{200b}', ""),
            _ => text.to_string(),
        }
    };
    let delta = &choice["delta"];
    let thought = REASONING.iter().find_map(|name| delta[*name].as_str());
    let content = match &delta["content"] {
        Value::String(text) => vec![(false, clean(text))],
        // Mistral sends a list when it thinks.
        Value::Array(parts) => parts
            .iter()
            .flat_map(|part| match part["thinking"].as_array() {
                Some(inner) => inner
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .map(|text| (true, text.to_string()))
                    .collect(),
                None => vec![(false, part["text"].as_str().unwrap_or_default().to_string())],
            })
            .collect(),
        _ => Vec::new(),
    };
    if let Some(thought) = thought {
        reader.reasoning(thought);
    }
    keep_details(reader, delta, thought.is_none());
    for (thinking, text) in content {
        if thinking {
            reader.reasoning(&text);
        } else {
            reader.text(&text);
        }
    }
    if let Some(refusal) = delta["refusal"].as_str() {
        reader.text(refusal);
    }
    for (position, call) in delta["tool_calls"].as_array().into_iter().flatten().enumerate() {
        let id = call["id"].as_str().filter(|id| !id.is_empty());
        let mut key = call["index"].as_u64().unwrap_or(position as u64).to_string();
        // Some servers number every call 0. A new id with a new name is a new call.
        if let (Some(id), Some(_)) = (id, call["function"]["name"].as_str()) {
            let taken = reader
                .calls
                .iter()
                .any(|open| open.key == key && open.id != id);
            if taken {
                reader.end_call(&key);
            }
        }
        if call["index"].is_null() {
            if let Some(id) = id {
                key = id.to_string();
            }
        }
        let arguments = match &call["function"]["arguments"] {
            Value::String(text) => match reader.protocol {
                Protocol::SapOrchestration => text.replace('\u{200b}', ""),
                _ => text.clone(),
            },
            Value::Null => String::new(),
            whole => whole.to_string(),
        };
        reader.call(&key, id, call["function"]["name"].as_str(), &arguments);
        if !call["extra_content"].is_null() {
            let id = reader.calls.iter().find(|open| open.key == key);
            if let Some(id) = id.map(|open| open.id.clone()) {
                kept(reader)["extra_content"][id] = call["extra_content"].clone();
            }
        }
    }
    if let Some(reason) = choice["finish_reason"].as_str().filter(|text| !text.is_empty()) {
        reader.finish = Some(match reason {
            "stop" | "eos" | "end_turn" => FinishReason::Stop,
            "length" | "max_tokens" => FinishReason::Length,
            "tool_calls" | "function_call" => FinishReason::ToolCalls,
            "content_filter" => FinishReason::ContentFilter,
            "error" => FinishReason::Error,
            _ => FinishReason::Unknown,
        });
    }
}

fn kept(reader: &mut Reader) -> &mut Value {
    if reader.keep.is_empty() {
        reader.keep.push(json!({}));
    }
    &mut reader.keep[0]
}

/// Gateways put signed thinking in `reasoning_details`, in pieces that have to
/// be put together again.
fn keep_details(reader: &mut Reader, delta: &Value, show: bool) {
    if let Some(opaque) = delta["reasoning_opaque"].as_str() {
        kept(reader)["reasoning_opaque"] = json!(opaque);
    }
    for detail in delta["reasoning_details"].as_array().into_iter().flatten() {
        if show {
            let text = detail["text"].as_str().or(detail["summary"].as_str());
            reader.reasoning(text.unwrap_or_default());
        }
        let Some(fields) = detail.as_object() else {
            continue;
        };
        let list = &mut kept(reader)["reasoning_details"];
        if !list.is_array() {
            *list = json!([]);
        }
        let list = list.as_array_mut().expect("just made a list");
        let same = list.last_mut().filter(|last| {
            last["type"] == detail["type"] && last["index"] == detail["index"]
        });
        let Some(last) = same else {
            list.push(detail.clone());
            continue;
        };
        for (name, value) in fields {
            match (name.as_str(), last[name].as_str(), value.as_str()) {
                ("text" | "summary" | "data", Some(before), Some(more)) => {
                    last[name] = json!(format!("{before}{more}"));
                }
                _ if !value.is_null() => last[name] = value.clone(),
                _ => {}
            }
        }
    }
}
