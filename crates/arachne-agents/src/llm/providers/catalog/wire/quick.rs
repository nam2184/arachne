//! Less thinking before an answer, for a user who waits for the first word.
//! Every provider has its own words for it.

use serde_json::{json, Value};

use super::Prompt;
use crate::llm::providers::catalog::connect::Protocol;

/// Asks for the model's lightest thinking. Returns whether there was a way to.
pub(super) fn ask(prompt: &Prompt, body: &mut Value) -> bool {
    let Some(entry) = prompt.entry else { return false };
    let is_off = entry.can_skip_thinking || entry.lightest_effort.as_deref() == Some("none");
    let effort = entry.lightest_effort.as_deref();
    let from = |makers: &[&str]| makers.iter().any(|maker| prompt.provider.starts_with(maker));
    let (key, value) = match (prompt.to.protocol, effort) {
        (Protocol::Responses, Some(effort)) => ("reasoning", json!({ "effort": effort })),
        (Protocol::Messages, _) if is_off => ("thinking", json!({ "type": "disabled" })),
        (Protocol::Messages, Some(effort)) => ("output_config", json!({ "effort": effort })),
        (Protocol::Gemini, _) => {
            let thinking = match effort.filter(|effort| *effort != "none") {
                Some(effort) => json!({ "thinkingLevel": effort }),
                None if is_off => json!({ "thinkingBudget": 0 }),
                None => return false,
            };
            body["generationConfig"]["thinkingConfig"] = thinking;
            return true;
        }
        (Protocol::Chat, _) if is_off && from(&["openrouter"]) => {
            ("reasoning", json!({ "enabled": false }))
        }
        (Protocol::Chat, Some(effort)) if from(&["openrouter"]) => {
            ("reasoning", json!({ "effort": effort }))
        }
        (Protocol::Chat, _) if is_off && from(&["deepseek", "zai", "zhipuai", "moonshotai"]) => {
            ("thinking", json!({ "type": "disabled" }))
        }
        (Protocol::Chat, _) if is_off && from(&["alibaba"]) => ("enable_thinking", json!(false)),
        (Protocol::Chat, Some(effort)) => ("reasoning_effort", json!(effort)),
        _ => return false,
    };
    body[key] = value;
    true
}
