use async_trait::async_trait;
use futures_util::StreamExt;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::watch;
use tokio_stream::Stream;

use super::events::LlmEvent;
use super::request::{LlmError, LlmRequest, LlmResponse};

/// Harness-side tool dispatcher invoked by the SDK provider for
/// every tool call the model issues. The signature matches the
/// `aisdk::core::tools::ToolFn` shape: a `&str` tool name and
/// JSON-parsed arguments in, a `Result<String, String>` result
/// out. Returning `Err(message)` is fed back to the model as a
/// tool error so it can self-correct.
pub type ToolDispatcherFn = dyn Fn(&str, serde_json::Value) -> Result<String, String> + Send + Sync;

/// Runs the tools of one request, for providers whose stream does that itself.
/// It belongs to the request, not to the provider: sessions share a provider,
/// and each one's tools work in its own folder, with its own permissions.
#[derive(Clone)]
pub struct ToolDispatcher(pub Arc<ToolDispatcherFn>);

impl std::fmt::Debug for ToolDispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ToolDispatcher")
    }
}

pub mod catalog;
pub(crate) mod error_parsing;
mod http;
pub mod minimax_token_plan;
mod openai_compatible_backend;
mod sdk;
pub mod sse_proxy;

pub use minimax_token_plan::MiniMaxTokenPlanProvider;
pub use sdk::*;
pub use sdk::{
    aisdk_api_key_env, aisdk_docs_url, aisdk_provider_base_url_env, aisdk_provider_from_config,
    aisdk_provider_model_env, aisdk_supported_provider_names,
};

/// The provider for a configuration. The catalog serves all but the two
/// sign-ins it does not know: ChatGPT accounts and MiniMax token plans.
pub fn provider_for_config(config: &crate::ProviderConfig) -> Option<Arc<dyn LlmProvider>> {
    if config.name == "minimax" && config.protocol == crate::ProviderProtocol::OpenAI {
        return Some(Arc::new(MiniMaxTokenPlanProvider::from_config(config)));
    }
    if config.auth_field_type == crate::ProviderAuthFieldType::ApiKey {
        if let Some(provider) = catalog::CatalogProvider::from_config(config) {
            return Some(Arc::new(provider));
        }
    }
    aisdk_provider_from_config(config)
}

/// The same provider with as little thinking before an answer as it allows.
pub fn quick_provider_for_config(config: &crate::ProviderConfig) -> Option<Arc<dyn LlmProvider>> {
    if config.auth_field_type == crate::ProviderAuthFieldType::ApiKey {
        if let Some(provider) = catalog::CatalogProvider::from_config(config) {
            return Some(Arc::new(provider.quick()));
        }
    }
    provider_for_config(config)
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn provider_name(&self) -> &str;
    fn supported_models(&self) -> Vec<String>;

    fn backend_name(&self) -> &str {
        "unknown"
    }

    async fn stream(&self, request: LlmRequest) -> Result<LlmStream, LlmError>;

    async fn complete(&self, request: LlmRequest) -> Result<LlmResponse, LlmError>
    where
        Self: Sized,
    {
        let stream = self.stream(request).await?;
        let events: Vec<LlmEvent> = stream.events.collect().await;
        Ok(LlmResponse::from_events(events))
    }

    fn model_base_url(&self) -> Option<&str>;
    fn api_key(&self) -> Option<&str>;

    fn uses_codex_oauth_endpoint(&self) -> bool {
        false
    }
}

pub struct LlmStream {
    pub events: Pin<Box<dyn Stream<Item = LlmEvent> + Send>>,
    pub abort_tx: Option<LlmStreamAbortHandle>,
}

impl LlmStream {
    pub fn abort(&self) {
        if let Some(tx) = self.abort_tx.as_ref() {
            tx.abort();
        }
    }
}

#[derive(Clone, Debug)]
pub struct LlmStreamAbortHandle {
    tx: watch::Sender<bool>,
}

impl LlmStreamAbortHandle {
    pub fn new() -> (Self, watch::Receiver<bool>) {
        let (tx, rx) = watch::channel(false);
        (Self { tx }, rx)
    }

    pub fn abort(&self) {
        let _ = self.tx.send(true);
    }
}

/// Helper used by provider implementations to extract the JSON
/// payload from an SSE `data: ...` line. Returns `None` if the
/// line is not a `data:` line.
pub fn parse_sse_line(line: &str) -> Option<String> {
    const PREFIX: &str = "data: ";
    line.strip_prefix(PREFIX).map(|s| s.to_string())
}

pub(super) fn log_sse_event_body(provider: &str, model: &str, body: &str) {
    const MAX_SSE_LOG_BYTES: usize = 32 * 1024;

    let body_truncated = body.len() > MAX_SSE_LOG_BYTES;
    let body_display: String = if body_truncated {
        body.chars().take(MAX_SSE_LOG_BYTES).collect()
    } else {
        body.to_string()
    };

    tracing::info!(
        provider = %provider,
        model = %model,
        body_bytes = body.len(),
        body_truncated,
        sse_done = body == "[DONE]" || body == "data: [DONE]",
        has_finish_reason = body.contains("\"finish_reason\""),
        body = %body_display,
        "llm sse response body"
    );
}

pub(super) fn openai_compatible_endpoint_url(base_url: &str, path: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    let path = path.trim_start_matches('/');
    if base_url.ends_with(&format!("/{path}")) {
        base_url.to_string()
    } else {
        format!("{base_url}/{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_url_appends_chat_completions_to_base_api_url() {
        assert_eq!(
            openai_compatible_endpoint_url("https://api.minimax.io/v1", "chat/completions"),
            "https://api.minimax.io/v1/chat/completions"
        );
    }

    #[test]
    fn endpoint_url_does_not_double_append_chat_completions() {
        assert_eq!(
            openai_compatible_endpoint_url(
                "https://api.minimax.io/v1/chat/completions/",
                "chat/completions",
            ),
            "https://api.minimax.io/v1/chat/completions"
        );
    }
}
