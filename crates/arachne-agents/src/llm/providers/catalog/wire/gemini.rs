//! Google's `streamGenerateContent`.

use serde_json::{json, Value};

use super::{Prompt, Reader, Turn};
use crate::llm::events::FinishReason;

pub(super) fn body(prompt: &Prompt) -> Value {
    let model = prompt.to.model.to_lowercase();
    // Models from Gemini 3 on refuse a tool call whose signature is missing,
    // unless the request says that it is gone.
    let signed = model.contains("gemini") && !model.contains("gemini-2");
    let mut contents: Vec<Value> = Vec::new();
    // The ids Google itself gave out. It refuses others.
    let mut own_ids: Vec<String> = Vec::new();
    for turn in &prompt.turns {
        let (role, parts) = match turn {
            Turn::User(text) => {
                let mut parts = vec![json!({ "text": text })];
                parts.extend(images(prompt, text));
                ("user", parts)
            }
            Turn::Assistant(assistant) => {
                let kept = prompt.recall(assistant);
                let kept = kept.as_ref().and_then(Value::as_array);
                let mut parts = Vec::new();
                if !assistant.text.is_empty() {
                    parts.push(json!({ "text": assistant.text }));
                }
                for (index, call) in assistant.calls.iter().enumerate() {
                    let mut part = json!({ "functionCall": {
                        "name": call.name,
                        "args": call.input,
                    }});
                    let known = kept
                        .into_iter()
                        .flatten()
                        .find(|value| value["call"] == call.id.as_str());
                    if known.is_some_and(|value| value["own_id"] == true) {
                        part["functionCall"]["id"] = json!(call.id);
                        own_ids.push(call.id.clone());
                    }
                    match known.map(|value| &value["signature"]) {
                        Some(signature @ Value::String(_)) => {
                            part["thoughtSignature"] = signature.clone();
                        }
                        None if signed && index == 0 => {
                            part["thoughtSignature"] = json!("skip_thought_signature_validator");
                        }
                        _ => {}
                    }
                    parts.push(part);
                }
                ("model", parts)
            }
            Turn::Results(outputs) => {
                let parts = outputs.iter().map(|output| {
                    let field = if output.failed { "error" } else { "output" };
                    let mut response = json!({ "name": output.name, "response": {} });
                    response["response"][field] = json!(output.text);
                    if own_ids.contains(&output.id) {
                        response["id"] = json!(output.id);
                    }
                    json!({ "functionResponse": response })
                });
                let mut parts: Vec<Value> = parts.collect();
                for output in outputs {
                    parts.extend(images(prompt, &output.text));
                }
                ("user", parts)
            }
        };
        contents.push(json!({ "role": role, "parts": parts }));
    }
    let mut body = json!({ "contents": contents });
    if !prompt.system.is_empty() {
        body["systemInstruction"] = json!({ "parts": [{ "text": prompt.system }] });
    }
    if !prompt.tools.is_empty() {
        let tools: Vec<Value> = prompt
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parametersJsonSchema": tool.parameters,
                })
            })
            .collect();
        body["tools"] = json!([{ "functionDeclarations": tools }]);
    }
    let mut config = json!({});
    if let Some(limit) = prompt.max_tokens {
        config["maxOutputTokens"] = json!(limit);
    }
    if let Some(temperature) = prompt.temperature {
        config["temperature"] = json!(temperature);
    }
    if prompt.reasons() {
        config["thinkingConfig"] = json!({ "includeThoughts": true });
    }
    body["generationConfig"] = config;
    body
}

fn images(prompt: &Prompt, text: &str) -> Vec<Value> {
    prompt
        .pictures(text)
        .map(|picture| {
            json!({ "inlineData": { "mimeType": picture.mime, "data": picture.data } })
        })
        .collect()
}

pub(super) fn read(reader: &mut Reader, data: &Value) -> Result<(), String> {
    if let Some(reason) = data["promptFeedback"]["blockReason"].as_str() {
        return Err(format!("Google blocked the request: {reason}"));
    }
    let usage = &data["usageMetadata"];
    if usage.is_object() {
        let thoughts = usage["thoughtsTokenCount"].as_u64();
        let output = usage["candidatesTokenCount"].as_u64().or(thoughts.map(|_| 0));
        let count = reader.count(
            usage["promptTokenCount"].as_u64(),
            output.map(|output| output + thoughts.unwrap_or(0)),
        );
        count.reasoning_tokens = thoughts.or(count.reasoning_tokens);
        count.cache_read_input_tokens = usage["cachedContentTokenCount"].as_u64();
    }
    let candidate = &data["candidates"][0];
    for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
        let text = part["text"].as_str().unwrap_or_default();
        if part["thought"].as_bool() == Some(true) {
            reader.reasoning(text);
        } else {
            reader.text(text);
        }
        let call = &part["functionCall"];
        if let Some(name) = call["name"].as_str() {
            let own_id = call["id"].as_str().filter(|id| !id.is_empty());
            let id = match own_id {
                Some(id) => id.to_string(),
                None => format!("call_{}", uuid::Uuid::new_v4().simple()),
            };
            let arguments = match &call["args"] {
                Value::Null => "{}".to_string(),
                args => args.to_string(),
            };
            reader.call(&id, Some(&id), Some(name), &arguments);
            reader.end_call(&id);
            reader.keep.push(json!({
                "call": id,
                "own_id": own_id.is_some(),
                "signature": part["thoughtSignature"],
            }));
        }
    }
    if let Some(reason) = candidate["finishReason"].as_str() {
        reader.finish = Some(match reason {
            "STOP" => FinishReason::Stop,
            "MAX_TOKENS" => FinishReason::Length,
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
                FinishReason::ContentFilter
            }
            "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => {
                return Err("The model wrote a tool call that Google could not read".to_string());
            }
            _ => FinishReason::Unknown,
        });
    }
    Ok(())
}
