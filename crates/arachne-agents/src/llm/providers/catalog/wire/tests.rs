use super::*;
use crate::llm::providers::catalog::credentials::Auth;
use crate::llm::request::LlmMessage;

fn to(protocol: Protocol, model: &str) -> Connection {
    Connection {
        protocol,
        url: String::new(),
        auth: Auth::None,
        headers: Vec::new(),
        model: model.to_string(),
        trusted: false,
        anthropic_version_in_body: None,
        watsonx_project: None,
    }
}

/// A finished tool step the way the runner stores it, then a new question.
fn after_a_tool(call: &str) -> LlmRequest {
    let mut assistant = LlmMessage::assistant("Looking.");
    assistant.content.push(ContentPart::tool_call(call, "read", json!({ "path": "a" })));
    assistant
        .content
        .push(ContentPart::tool_result(call, "read", json!({ "text": "hello" })));
    LlmRequest::new("m", "p")
        .with_system("Be brief.")
        .with_message(LlmMessage::user("Read a"))
        .with_message(assistant)
        .with_message(LlmMessage::system("Mode: ask"))
        .with_tools([ToolDefinition::new("read", "Reads", json!({}))])
        .max_tokens(100_000)
}

/// Feeds a recorded stream and writes the events as short text.
fn read(provider: &str, to: &Connection, messages: &[(&str, Value)]) -> Vec<String> {
    let request = LlmRequest::new("m", "p");
    let mut reader = Reader::new(&Prompt::new(provider, to, None, &request));
    for (name, data) in messages {
        reader.read(name, data).unwrap();
    }
    reader.end().unwrap();
    let events = reader.take().into_iter();
    events
        .filter_map(|event| match event {
            LlmEvent::TextDelta { text, .. } => Some(format!("text {text}")),
            LlmEvent::ReasoningDelta { text, .. } => Some(format!("think {text}")),
            LlmEvent::ToolCall { id, name, input, .. } => Some(format!("call {id} {name} {input}")),
            LlmEvent::Finish { reason, usage } => {
                let usage = usage.unwrap_or_default();
                Some(format!("{reason} {:?}/{:?}", usage.input_tokens, usage.output_tokens))
            }
            _ => None,
        })
        .collect()
}

fn body(provider: &str, to: &Connection, request: &LlmRequest) -> Value {
    Prompt::new(provider, to, None, request).body()
}

#[test]
fn chat_puts_calls_together_and_answers_them() {
    let to = to(Protocol::Chat, "some/model");
    let piece = |delta: Value| ("", json!({ "choices": [{ "delta": delta }] }));
    let call = |index: u32, id: Value, name: Value, arguments: &str| {
        json!({ "tool_calls": [{ "index": index, "id": id,
            "function": { "name": name, "arguments": arguments } }] })
    };
    let seen = read("chat", &to, &[
        piece(json!({ "reasoning_content": "Hm" })),
        piece(json!({ "content": "Hi" })),
        piece(call(0, json!("c1"), json!("read"), "{\"path\"")),
        piece(call(1, json!("c2"), json!("list"), "")),
        piece(call(0, Value::Null, Value::Null, ":\"a\"}")),
        ("", json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] })),
        ("", json!({ "choices": [], "usage": { "prompt_tokens": 5, "completion_tokens": 2 } })),
    ]);
    assert_eq!(seen, [
        "think Hm",
        "text Hi",
        "call c1 read {\"path\":\"a\"}",
        "call c2 list {}",
        "tool_calls Some(5)/Some(2)",
    ]);

    let body = body("chat", &to, &after_a_tool("c1"));
    let roles: Vec<_> = body["messages"].as_array().unwrap().iter().map(|m| &m["role"]).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
    assert_eq!(body["messages"][0]["content"], "Be brief.\n\nMode: ask");
    assert_eq!(body["messages"][3]["content"], "hello");
    assert_eq!(body["max_tokens"], 32_000);
    assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
}

#[test]
fn chat_returns_signed_thinking_from_gateways() {
    let to = to(Protocol::Chat, "google/gemini-4-argon");
    let detail = |part: Value| {
        ("", json!({ "choices": [{ "delta": { "reasoning_details": [part] } }] }))
    };
    read("openrouter", &to, &[
        detail(json!({ "type": "reasoning.text", "index": 0, "text": "a" })),
        detail(json!({ "type": "reasoning.text", "index": 0, "text": "b", "signature": "S" })),
        ("", json!({ "choices": [{ "finish_reason": "tool_calls", "delta": { "tool_calls": [
            { "index": 0, "id": "gw1", "function": { "name": "read", "arguments": "{}" } }] } }] })),
    ]);
    let body = body("openrouter", &to, &after_a_tool("gw1"));
    assert_eq!(
        body["messages"][2]["reasoning_details"],
        json!([{ "type": "reasoning.text", "index": 0, "text": "ab", "signature": "S" }])
    );
}

#[test]
fn mistral_ids_have_nine_letters() {
    let to = to(Protocol::Chat, "mistral-large");
    let body = body("mistral", &to, &after_a_tool("call_0123-456789"));
    let id = body["messages"][2]["tool_calls"][0]["id"].as_str().unwrap();
    assert_eq!(id.len(), 9);
    assert_eq!(body["messages"][3]["tool_call_id"], id);
    assert!(body["stream_options"].is_null());
}

#[test]
fn sap_leaves_code_alone() {
    let to = to(Protocol::SapOrchestration, "gpt-5");
    let request = after_a_tool("c").with_message(LlmMessage::user("fix {{ x }}"));
    let body = body("sap-ai-core", &to, &request);
    let prompt = &body["config"]["modules"]["prompt_templating"]["prompt"];
    let last = prompt["template"].as_array().unwrap().last().unwrap();
    assert_eq!(last["content"], "fix {\u{200b}{ x }}");
    let chunk = json!({ "final_result": { "choices": [{
        "delta": { "content": "{\u{200b}{ x }}" }, "finish_reason": "stop" }] } });
    assert_eq!(read("sap-ai-core", &to, &[("", chunk)])[0], "text {{ x }}");
}

#[test]
fn responses_keeps_encrypted_reasoning() {
    let to = to(Protocol::Responses, "gpt");
    let reasoning = json!({ "type": "reasoning", "id": "rs", "summary": [], "encrypted_content": "E" });
    let call = json!({ "type": "function_call", "call_id": "r1", "name": "read", "arguments": "{}" });
    let seen = read("openai", &to, &[
        ("", json!({ "type": "response.output_item.done", "output_index": 0, "item": reasoning })),
        ("", json!({ "type": "response.output_item.added", "output_index": 1,
            "item": { "type": "function_call", "call_id": "r1", "name": "read" } })),
        ("", json!({ "type": "response.function_call_arguments.delta", "output_index": 1, "delta": "{}" })),
        ("", json!({ "type": "response.output_item.done", "output_index": 1, "item": call })),
        ("", json!({ "type": "response.completed",
            "response": { "usage": { "input_tokens": 3, "output_tokens": 1 } } })),
    ]);
    assert_eq!(seen, ["call r1 read {}", "tool_calls Some(3)/Some(1)"]);
    let body = body("openai", &to, &after_a_tool("r1"));
    let kinds: Vec<_> = body["input"].as_array().unwrap().iter().map(|item| &item["type"]).collect();
    assert_eq!(kinds, [
        &Value::Null,
        &json!("reasoning"),
        &Value::Null,
        &json!("function_call"),
        &json!("function_call_output"),
    ]);
}

#[test]
fn messages_returns_signed_thinking_first() {
    let to = to(Protocol::Messages, "claude");
    let delta = |index: u32, delta: Value| {
        ("", json!({ "type": "content_block_delta", "index": index, "delta": delta }))
    };
    let stop = |index: u32| ("", json!({ "type": "content_block_stop", "index": index }));
    let seen = read("anthropic", &to, &[
        ("", json!({ "type": "message_start", "message": { "usage": {
            "input_tokens": 4, "cache_read_input_tokens": 6, "output_tokens": 1 } } })),
        ("", json!({ "type": "content_block_start", "index": 0,
            "content_block": { "type": "thinking", "thinking": "" } })),
        delta(0, json!({ "type": "thinking_delta", "thinking": "Hm" })),
        delta(0, json!({ "type": "signature_delta", "signature": "S" })),
        stop(0),
        ("", json!({ "type": "content_block_start", "index": 1,
            "content_block": { "type": "tool_use", "id": "t1", "name": "read", "input": {} } })),
        delta(1, json!({ "type": "input_json_delta", "partial_json": "{\"path\":\"a\"}" })),
        stop(1),
        ("", json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" },
            "usage": { "output_tokens": 9 } })),
        ("", json!({ "type": "message_stop" })),
    ]);
    assert_eq!(seen, [
        "think Hm",
        "call t1 read {\"path\":\"a\"}",
        "tool_calls Some(10)/Some(9)",
    ]);
    let request = after_a_tool("t1").with_message(LlmMessage::user("And now?"));
    let body = body("anthropic", &to, &request);
    let turns = body["messages"].as_array().unwrap();
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[1]["content"][0], json!({ "type": "thinking", "thinking": "Hm", "signature": "S" }));
    assert_eq!(turns[2]["content"][0]["type"], "tool_result");
    assert_eq!(turns[2]["content"][1]["text"], "And now?");
}

#[test]
fn gemini_returns_its_signature_or_says_it_is_gone() {
    let to = to(Protocol::Gemini, "gemini-4-argon");
    let seen = read("google", &to, &[("", json!({
        "candidates": [{ "finishReason": "STOP", "content": { "parts": [
            { "text": "Hm", "thought": true },
            { "functionCall": { "id": "g1", "name": "read", "args": { "path": "a" } },
              "thoughtSignature": "S" },
        ] } }],
        "usageMetadata": { "promptTokenCount": 5, "candidatesTokenCount": 2, "thoughtsTokenCount": 3 },
    }))]);
    assert_eq!(seen, [
        "think Hm",
        "call g1 read {\"path\":\"a\"}",
        "tool_calls Some(5)/Some(5)",
    ]);
    let known = body("google", &to, &after_a_tool("g1"));
    let part = &known["contents"][1]["parts"][1];
    assert_eq!((&part["thoughtSignature"], &part["functionCall"]["id"]), (&json!("S"), &json!("g1")));
    assert_eq!(known["contents"][2]["parts"][0]["functionResponse"]["id"], "g1");
    let foreign = body("google", &to, &after_a_tool("other"));
    let part = &foreign["contents"][1]["parts"][1];
    assert_eq!(part["thoughtSignature"], "skip_thought_signature_validator");
    assert!(part["functionCall"]["id"].is_null());
}

fn frame(name: &str, data: &Value) -> Vec<u8> {
    let mut head = Vec::new();
    for (key, value) in [(":event-type", name), (":message-type", "event")] {
        head.push(key.len() as u8);
        head.extend(key.bytes());
        head.push(7);
        head.extend((value.len() as u16).to_be_bytes());
        head.extend(value.bytes());
    }
    let data = data.to_string();
    let mut frame = Vec::new();
    frame.extend(((head.len() + data.len() + 16) as u32).to_be_bytes());
    frame.extend((head.len() as u32).to_be_bytes());
    frame.extend([0; 4]);
    frame.extend(head);
    frame.extend(data.bytes());
    frame.extend([0; 4]);
    frame
}

#[test]
fn bedrock_reads_amazons_frames_at_any_cut() {
    let to = to(Protocol::Converse, "anthropic.claude");
    let stream: Vec<u8> = [
        frame("contentBlockDelta", &json!({ "contentBlockIndex": 0,
            "delta": { "reasoningContent": { "text": "Hm" } } })),
        frame("contentBlockDelta", &json!({ "contentBlockIndex": 0,
            "delta": { "reasoningContent": { "signature": "S" } } })),
        frame("contentBlockStart", &json!({ "contentBlockIndex": 1,
            "start": { "toolUse": { "toolUseId": "b1", "name": "read" } } })),
        frame("contentBlockDelta", &json!({ "contentBlockIndex": 1,
            "delta": { "toolUse": { "input": "{}" } } })),
        frame("contentBlockStop", &json!({ "contentBlockIndex": 1 })),
        frame("messageStop", &json!({ "stopReason": "tool_use" })),
    ]
    .concat();
    let mut frames = Frames::default();
    let mut messages = Vec::new();
    for bytes in stream.chunks(7) {
        frames.push(bytes);
        messages.extend(std::iter::from_fn(|| frames.next().unwrap()));
    }
    let messages: Vec<_> = messages.iter().map(|(name, data)| (name.as_str(), data.clone())).collect();
    assert_eq!(read("amazon-bedrock", &to, &messages), [
        "think Hm",
        "call b1 read {}",
        "tool_calls None/None",
    ]);
    let body = body("amazon-bedrock", &to, &after_a_tool("b1"));
    assert_eq!(
        body["messages"][1]["content"][0],
        json!({ "reasoningContent": { "reasoningText": { "text": "Hm", "signature": "S" } } })
    );
    assert_eq!(body["messages"][2]["content"][0]["toolResult"]["status"], "success");
}

#[test]
fn a_cut_off_call_still_gets_an_answer() {
    let mut assistant = LlmMessage::assistant("");
    assistant.content.push(ContentPart::tool_call("x", "read", json!({})));
    let request = LlmRequest::new("m", "p")
        .with_message(LlmMessage::user("Go"))
        .with_message(assistant)
        .with_message(LlmMessage::user("Hello?"))
        .with_tools([ToolDefinition::new("read", "Reads", json!({}))]);
    let to = to(Protocol::Chat, "m");
    let prompt = Prompt::new("p", &to, None, &request);
    assert!(matches!(&prompt.turns[2], Turn::Results(outputs) if outputs[0].failed));
    // Without tools, as when summarizing, the call becomes plain text.
    let request = LlmRequest { tools: Vec::new(), ..request };
    let prompt = Prompt::new("p", &to, None, &request);
    assert!(!prompt.turns.iter().any(|turn| matches!(turn, Turn::Results(_))));
}

#[test]
fn an_answer_that_breaks_off_is_an_error() {
    let to = to(Protocol::Chat, "m");
    let request = LlmRequest::new("m", "p");
    let mut reader = Reader::new(&Prompt::new("p", &to, None, &request));
    reader.read("", &json!({ "choices": [{ "delta": { "content": "Hi" } }] })).unwrap();
    assert!(reader.end().is_err());
}

#[test]
fn schemas_follow_the_models_rules() {
    let schema = json!({ "properties": { "a": { "enum": ["x"] } }, "required": ["a", "b"] });
    let gemini = schema::Rules::of(Protocol::Gemini, "gemini-4").clean(&schema);
    assert_eq!(gemini["required"], json!(["a"]));
    let kimi = schema::Rules::of(Protocol::Chat, "kimi-k3").clean(&schema);
    assert_eq!(kimi["properties"]["a"]["type"], "string");
}

#[test]
fn quick_answers_are_asked_for_in_each_providers_words() {
    let entry = |lightest: Option<&str>, off: bool| ModelEntry {
        lightest_effort: lightest.map(str::to_string),
        can_skip_thinking: off,
        ..ModelEntry::default()
    };
    let quick = |provider: &str, protocol: Protocol, entry: ModelEntry, path: &str| {
        let to = to(protocol, "m");
        let request = LlmRequest::new("m", "p").with_message(LlmMessage::user("Hi"));
        let body = Prompt::new(provider, &to, Some(&entry), &request).quick_body()?;
        Some(body.pointer(path).cloned().unwrap_or_default())
    };
    let off = json!({ "type": "disabled" });
    for (provider, protocol, entry, path, wanted) in [
        ("openai", Protocol::Responses, entry(Some("none"), false), "/reasoning/effort", json!("none")),
        ("anthropic", Protocol::Messages, entry(Some("low"), false), "/output_config/effort", json!("low")),
        ("anthropic", Protocol::Messages, entry(None, true), "/thinking", off.clone()),
        ("google", Protocol::Gemini, entry(Some("low"), false), "/generationConfig/thinkingConfig/thinkingLevel", json!("low")),
        ("groq", Protocol::Chat, entry(Some("low"), false), "/reasoning_effort", json!("low")),
        ("openrouter", Protocol::Chat, entry(None, true), "/reasoning/enabled", json!(false)),
        ("deepseek", Protocol::Chat, entry(Some("low"), true), "/thinking", off),
    ] {
        assert_eq!(quick(provider, protocol, entry, path), Some(wanted), "{provider} {path}");
    }
    assert_eq!(quick("groq", Protocol::Chat, entry(None, false), ""), None);
}
