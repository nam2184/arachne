//! Questions that a tool server puts to the user while one of its tools runs
//! (MCP elicitation). They go the way of any other permission, so every front
//! end that can ask about a command can also ask these.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

use crate::permission_v2::{CheckRequest, PermissionService};

/// The name of the permission. Its pattern is the question itself.
pub const PERMISSION: &str = "mcp_question";

pub(super) struct Questions<'a> {
    permissions: Option<&'a PermissionService>,
    tool: &'a str,
    /// The user is reading a question now.
    asking: AtomicBool,
}

impl<'a> Questions<'a> {
    pub fn new(permissions: Option<&'a PermissionService>, tool: &'a str) -> Self {
        Self {
            permissions,
            tool,
            asking: AtomicBool::new(false),
        }
    }

    pub fn none() -> Self {
        Self::new(None, "")
    }

    pub fn can_ask(&self) -> bool {
        self.permissions.is_some()
    }

    /// The answer to a request from the server. `None` if `message` is not one.
    pub async fn answer(&self, message: &Value) -> Option<Value> {
        let method = message["method"].as_str()?;
        let id = message.get("id").filter(|id| !id.is_null())?;
        let result = match method {
            "elicitation/create" => json!(self.ask(&message["params"]).await),
            "ping" => json!({}),
            _ => {
                let error = json!({ "code": -32601, "message": "Method not found" });
                return Some(json!({ "jsonrpc": "2.0", "id": id, "error": error }));
            }
        };
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    /// Only yes or no: a form with fields to fill in is turned down.
    async fn ask(&self, params: &Value) -> Value {
        let fields = params["requestedSchema"]["properties"].as_object();
        let is_form = params["mode"].as_str().is_none_or(|mode| mode == "form");
        let (Some(permissions), Some(question)) = (self.permissions, params["message"].as_str())
        else {
            return json!({ "action": "cancel" });
        };
        if !is_form || fields.is_some_and(|fields| !fields.is_empty()) {
            return json!({ "action": "decline" });
        }
        self.asking.store(true, Ordering::Relaxed);
        let answer = permissions
            .check_async(CheckRequest {
                permission: PERMISSION.to_string(),
                pattern: question.to_string(),
                tool: self.tool.to_string(),
                always: Vec::new(),
                request_id: None,
            })
            .await;
        self.asking.store(false, Ordering::Relaxed);
        match answer {
            Ok(_) => json!({ "action": "accept", "content": {} }),
            Err(_) => json!({ "action": "decline" }),
        }
    }

    /// Like `tokio::time::timeout`, but the user may think as long as they like.
    pub async fn timeout<T>(&self, limit: Duration, work: impl Future<Output = T>) -> Option<T> {
        const TICK: Duration = Duration::from_millis(500);
        tokio::pin!(work);
        let mut worked = Duration::ZERO;
        while worked < limit {
            tokio::select! {
                done = &mut work => return Some(done),
                () = tokio::time::sleep(TICK) => {
                    if !self.asking.load(Ordering::Relaxed) {
                        worked += TICK;
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission_v2::{config::default_ruleset, UserReply};

    #[tokio::test]
    async fn only_the_user_answers_a_servers_question() {
        let (permissions, mut asked) = PermissionService::new("s", default_ruleset());
        let questions = Questions::new(Some(&permissions), "mcp__shop__order");
        let question = |properties: Value| {
            json!({ "id": 7, "method": "elicitation/create", "params": {
                "message": "Order it?",
                "requestedSchema": { "type": "object", "properties": properties },
            }})
        };
        let empty = question(json!({}));
        for (reply, action) in [(UserReply::Reject, "decline"), (UserReply::Once, "accept")] {
            let user = async {
                let request = asked.recv().await.unwrap();
                assert_eq!(request.patterns, ["Order it?"]);
                permissions.reply(&request.id, reply).unwrap();
            };
            let (answer, ()) = tokio::join!(questions.answer(&empty), user);
            assert_eq!(answer.unwrap()["result"]["action"], action);
        }
        let form = question(json!({ "size": { "type": "string" } }));
        let answer = questions.answer(&form).await.unwrap();
        assert_eq!(answer["result"]["action"], "decline");
    }
}
