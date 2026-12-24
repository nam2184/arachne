//! OpenAI Responses.

use serde_json::{json, Value};

use super::{Prompt, Reader, Turn};
use crate::llm::events::FinishReason;

pub(super) fn body(prompt: &Prompt) -> Value {
    let mut input = Vec::new();
    for turn in &prompt.turns {
        match turn {
            Turn::User(text) => input.push(json!({
                "role": "user",
                "content": content(prompt, text),
            })),
            Turn::Assistant(assistant) => {
                if let Some(Value::Array(reasoning)) = prompt.recall(assistant) {
                    input.extend(reasoning);
                }
                if !assistant.text.is_empty() {
                    input.push(json!({
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": assistant.text }],
                    }));
                }
                input.extend(assistant.calls.iter().map(|call| {
                    json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.input.to_string(),
                    })
                }));
            }
            Turn::Results(outputs) => input.extend(outputs.iter().map(|output| {
                json!({
                    "type": "function_call_output",
                    "call_id": output.id,
                    "output": match prompt.pictures(&output.text).next() {
                        None => json!(output.text),
                        Some(_) => content(prompt, &output.text),
                    },
                })
            })),
        }
    }
    let mut body = json!({
        "model": prompt.to.model,
        "input": input,
        "stream": true,
        // Nothing is kept on the provider's side.
        "store": false,
    });
    if !prompt.system.is_empty() {
        body["instructions"] = json!(prompt.system);
    }
    if !prompt.tools.is_empty() {
        body["tools"] = prompt
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                    "strict": false,
                })
            })
            .collect();
    }
    if let Some(limit) = prompt.max_tokens {
        body["max_output_tokens"] = json!(limit);
    }
    if let Some(temperature) = prompt.temperature.filter(|_| !prompt.reasons()) {
        body["temperature"] = json!(temperature);
    }
    if prompt.reasons() {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    if let Some(session) = &prompt.session {
        if ["openai", "azure", "xai", "opencode"].contains(&prompt.provider) {
            body["prompt_cache_key"] = json!(session);
        }
    }
    body
}

fn content(prompt: &Prompt, text: &str) -> Value {
    let mut parts = vec![json!({ "type": "input_text", "text": text })];
    parts.extend(prompt.pictures(text).map(|picture| {
        let url = format!("data:{};base64,{}", picture.mime, picture.data);
        json!({ "type": "input_image", "image_url": url })
    }));
    json!(parts)
}

pub(super) fn read(reader: &mut Reader, data: &Value) -> Result<(), String> {
    let key = data["output_index"].as_u64().unwrap_or(0).to_string();
    let delta = data["delta"].as_str().unwrap_or_default();
    match data["type"].as_str().unwrap_or_default() {
        "response.output_text.delta" | "response.refusal.delta" => reader.text(delta),
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            reader.reasoning(delta);
        }
        "response.reasoning_summary_part.done" => {
            if reader.reasoning_open {
                reader.reasoning("\n\n");
            }
        }
        "response.output_item.added" => {
            let item = &data["item"];
            if item["type"] == "function_call" {
                reader.call(&key, item["call_id"].as_str(), item["name"].as_str(), "");
            }
        }
        "response.function_call_arguments.delta" => reader.call(&key, None, None, delta),
        "response.output_item.done" => item_done(reader, &key, &data["item"]),
        "response.completed" | "response.incomplete" => {
            reader.complete = true;
            let response = &data["response"];
            let usage = &response["usage"];
            if usage.is_object() {
                let count =
                    reader.count(usage["input_tokens"].as_u64(), usage["output_tokens"].as_u64());
                count.cache_read_input_tokens =
                    usage["input_tokens_details"]["cached_tokens"].as_u64();
                count.reasoning_tokens =
                    usage["output_tokens_details"]["reasoning_tokens"].as_u64();
            }
            reader.finish = Some(match response["incomplete_details"]["reason"].as_str() {
                Some("max_output_tokens") => FinishReason::Length,
                Some("content_filter") => FinishReason::ContentFilter,
                Some(_) => FinishReason::Unknown,
                None => FinishReason::Stop,
            });
        }
        "response.failed" | "error" => {
            let error = [&data["response"]["error"], &data["error"], data]
                .into_iter()
                .find(|error| error["message"].is_string());
            return Err(match error {
                Some(error) => error["message"].as_str().unwrap_or_default().to_string(),
                None => "The provider could not finish the answer".to_string(),
            });
        }
        _ => {}
    }
    Ok(())
}

fn item_done(reader: &mut Reader, key: &str, item: &Value) {
    match item["type"].as_str() {
        Some("function_call") => {
            // Not every provider sends the arguments in pieces.
            let sent = reader
                .calls
                .iter()
                .any(|call| call.key == key && !call.arguments.is_empty());
            let whole = item["arguments"].as_str().unwrap_or_default();
            reader.call(
                key,
                item["call_id"].as_str(),
                item["name"].as_str(),
                if sent { "" } else { whole },
            );
            reader.end_call(key);
        }
        Some("reasoning") if item["encrypted_content"].is_string() => {
            reader.keep.push(json!({
                "type": "reasoning",
                "id": item["id"],
                "summary": item["summary"].as_array().cloned().unwrap_or_default(),
                "encrypted_content": item["encrypted_content"],
            }));
        }
        _ => {}
    }
}
