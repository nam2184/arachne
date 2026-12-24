//! Every model provider OpenCode offers, except OpenCode Go.
//!
//! OpenCode does not integrate its providers one by one. It reads the public
//! models.dev catalog, which says for each provider and model which wire
//! protocol to speak and at which address, and keeps extra code only for the
//! few that sign in differently. This module does the same:
//!
//! - `mod.rs` is the catalog: a snapshot in the binary, refreshed on disk.
//! - `connect.rs` turns a provider and model into an address and a protocol.
//! - `credentials.rs` signs requests for the clouds that need more than a key.
//! - `wire/` speaks the protocols.
//! - `provider.rs` is the [`LlmProvider`](crate::LlmProvider) on top.

mod connect;
mod credentials;
mod provider;
mod wire;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use connect::{provider_settings, save_provider_setting};
pub use provider::{CatalogProvider, ADDRESS_SETTING};

const SOURCE: &str = "https://models.dev/api.json";
const FRESH: Duration = Duration::from_secs(24 * 60 * 60);

/// OpenCode Go is a subscription for OpenCode itself. The other two are old
/// names of `azure` and `google-vertex`, which OpenCode hides as well.
const EXCLUDED: [&str; 3] = [
    "opencode-go",
    "azure-cognitive-services",
    "google-vertex-anthropic",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Catalog {
    providers: BTreeMap<String, ProviderEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderEntry {
    pub name: String,
    /// Environment variables the provider reads: its key and address parts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// The JavaScript package the catalog names. It stands for a protocol.
    pub npm: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// Newest first.
    pub models: Vec<ModelEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub name: String,
    #[serde(rename = "ctx")]
    pub context: usize,
    #[serde(rename = "out")]
    pub output: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub npm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reasoning: bool,
    /// The least effort the model takes, if that is less than its usual.
    #[serde(rename = "least", default, skip_serializing_if = "Option::is_none")]
    pub lightest_effort: Option<String>,
    /// Whether thinking can be turned off.
    #[serde(rename = "off", default, skip_serializing_if = "std::ops::Not::not")]
    pub can_skip_thinking: bool,
    /// The message field in which the model wants its earlier thinking back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interleaved: Option<String>,
    /// Whether the model can look at pictures.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sees: bool,
}

impl ModelEntry {
    pub fn can_be_quick(&self) -> bool {
        self.can_skip_thinking || self.lightest_effort.is_some()
    }

    /// The longest answer to ask for. Providers reserve all of it against the
    /// context and the balance, so it stays at what an answer needs.
    pub fn answer_limit(&self) -> usize {
        let mut limit = 32_000;
        if self.output > 0 {
            limit = limit.min(self.output);
        }
        if self.context > 0 {
            limit = limit.min(self.context / 2);
        }
        limit.max(1)
    }
}

impl Catalog {
    /// Reads the models.dev format, keeping the models that can run an agent:
    /// the ones that write text and call tools.
    pub fn from_models_dev(raw: &Value) -> Result<Self, String> {
        let source = raw.as_object().ok_or("The model list is not an object")?;
        let text = |value: &Value, key: &str| value[key].as_str().map(str::to_string);
        let mut providers = BTreeMap::new();
        for (id, provider) in source {
            if EXCLUDED.contains(&id.as_str()) {
                continue;
            }
            let Some(npm) = text(provider, "npm") else {
                continue;
            };
            let mut models: Vec<(String, ModelEntry)> = provider["models"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, model)| {
                    model["tool_call"].as_bool() == Some(true)
                        && model["status"].as_str() != Some("deprecated")
                        && model["modalities"]["output"]
                            .as_array()
                            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "text"))
                })
                .map(|(model_id, model)| {
                    let own = &model["provider"];
                    let released = text(model, "release_date").unwrap_or_default();
                    let size = |key: &str| model["limit"][key].as_u64().unwrap_or(0) as usize;
                    let ways = || model["reasoning_options"].as_array().into_iter().flatten();
                    let efforts: Vec<&str> = ways()
                        .filter(|way| way["type"] == "effort")
                        .flat_map(|way| way["values"].as_array().into_iter().flatten())
                        .filter_map(Value::as_str)
                        .collect();
                    let entry = ModelEntry {
                        lightest_effort: ["none", "minimal", "low"]
                            .into_iter()
                            .find(|effort| efforts.contains(effort))
                            .map(str::to_string),
                        can_skip_thinking: ways().any(|way| way["type"] == "toggle"),
                        id: model_id.clone(),
                        name: text(model, "name").unwrap_or_else(|| model_id.clone()),
                        context: size("context"),
                        output: size("output"),
                        npm: text(own, "npm"),
                        api: text(own, "api"),
                        shape: text(own, "shape"),
                        reasoning: model["reasoning"].as_bool() == Some(true),
                        sees: model["modalities"]["input"]
                            .as_array()
                            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "image")),
                        interleaved: text(&model["interleaved"], "field"),
                    };
                    (released, entry)
                })
                .collect();
            models.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
            providers.insert(
                id.clone(),
                ProviderEntry {
                    name: text(provider, "name").unwrap_or_else(|| id.clone()),
                    env: provider["env"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|name| name.as_str().map(str::to_string))
                        .collect(),
                    npm,
                    api: text(provider, "api"),
                    doc: text(provider, "doc"),
                    models: models.into_iter().map(|(_, model)| model).collect(),
                },
            );
        }
        if providers.len() < 50 {
            return Err(format!(
                "The model list has only {} providers",
                providers.len()
            ));
        }
        Ok(Self { providers }.with_local_servers())
    }

    /// Model servers on the user's own computer or network. They list their
    /// models themselves, so the catalog knows only where they usually are.
    fn with_local_servers(mut self) -> Self {
        for (id, name, address) in [
            ("ollama", "Ollama", "http://localhost:11434/v1"),
            ("lmstudio", "LM Studio", "http://localhost:1234/v1"),
            ("vllm", "vLLM", "http://localhost:8000/v1"),
            ("litellm", "LiteLLM", "http://localhost:4000/v1"),
        ] {
            let entry = self.providers.entry(id.to_string()).or_default();
            entry.name = name.to_string();
            entry.npm = "@ai-sdk/openai-compatible".to_string();
            entry.api = Some(address.to_string());
            if id == "litellm" {
                entry.env = vec!["LITELLM_API_KEY".to_string()];
            }
        }
        self
    }

    pub fn provider(&self, id: &str) -> Option<&ProviderEntry> {
        self.providers.get(id)
    }

    pub fn providers(&self) -> impl Iterator<Item = (&str, &ProviderEntry)> {
        self.providers.iter().map(|(id, entry)| (id.as_str(), entry))
    }

    pub fn model(&self, provider: &str, model: &str) -> Option<&ModelEntry> {
        self.provider(provider)?
            .models
            .iter()
            .find(|entry| entry.id == model)
    }
}

impl ProviderEntry {
    /// The model to start with when the user has not picked one.
    pub fn default_model(&self) -> Option<&ModelEntry> {
        let settled = |model: &&ModelEntry| {
            !["preview", "alpha", "beta", "exp", "free"]
                .iter()
                .any(|word| model.id.contains(word))
        };
        self.models.iter().find(settled).or(self.models.first())
    }

    pub fn is_local(&self) -> bool {
        self.api.as_deref().is_some_and(|address| {
            address.starts_with("http://localhost") || address.starts_with("http://127.0.0.1")
        }) || self.npm == "@qvac/ai-sdk-provider"
    }
}

fn cache_file() -> PathBuf {
    crate::paths::cache_dir().join("providers.json")
}

fn current() -> &'static RwLock<Arc<Catalog>> {
    static CATALOG: OnceLock<RwLock<Arc<Catalog>>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let saved = std::fs::read(cache_file())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let catalog = saved.unwrap_or_else(|| {
            serde_json::from_str(include_str!("../../../../../../config/providers.json"))
                .expect("config/providers.json is written by this module")
        });
        RwLock::new(Arc::new(catalog))
    })
}

pub fn catalog() -> Arc<Catalog> {
    Arc::clone(&current().read())
}

/// Fetches the list again and keeps it for the next start.
pub async fn refresh_catalog() -> Result<Arc<Catalog>, String> {
    let raw: Value = crate::ssrf::provider_client()
        .get(SOURCE)
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|error| error.to_string())?
        .json()
        .await
        .map_err(|error| error.to_string())?;
    let catalog = Arc::new(Catalog::from_models_dev(&raw)?);
    let file = cache_file();
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(file.parent().expect("the cache file has a folder"))?;
        // Another Arachne may be reading, so the file appears complete or not at all.
        let part = file.with_extension(format!("{}.part", std::process::id()));
        std::fs::write(&part, serde_json::to_vec(&*catalog)?)?;
        std::fs::rename(part, &file)
    };
    if let Err(error) = write() {
        tracing::warn!(%error, "could not keep the model list");
    }
    *current().write() = Arc::clone(&catalog);
    Ok(catalog)
}

/// Fetches the list when it is more than a day old. Being offline is fine.
pub async fn refresh_catalog_if_old() {
    let age = std::fs::metadata(cache_file())
        .and_then(|data| data.modified())
        .ok()
        .and_then(|time| time.elapsed().ok());
    if age.is_none_or(|age| age > FRESH) {
        if let Err(error) = refresh_catalog().await {
            tracing::info!(%error, "kept the model list from before");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn embedded() -> Catalog {
        serde_json::from_str(include_str!("../../../../../../config/providers.json")).unwrap()
    }

    /// `ARACHNE_MODELS_DEV=<api.json> cargo test -p arachne-agents write_snapshot -- --ignored`
    #[test]
    #[ignore = "writes config/providers.json"]
    fn write_snapshot() {
        let raw = std::fs::read(std::env::var("ARACHNE_MODELS_DEV").unwrap()).unwrap();
        let catalog = Catalog::from_models_dev(&serde_json::from_slice(&raw).unwrap()).unwrap();
        let file = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config/providers.json"
        );
        std::fs::write(file, serde_json::to_vec(&catalog).unwrap()).unwrap();
    }

    #[test]
    fn has_opencodes_providers_but_not_its_subscription() {
        let catalog = embedded();
        assert!(catalog.providers().count() > 300);
        assert!(catalog.provider("opencode-go").is_none());
        for id in ["opencode", "openrouter", "google", "azure", "amazon-bedrock", "ollama"] {
            assert!(catalog.provider(id).is_some(), "{id} is missing");
        }
    }

    #[test]
    fn every_model_has_a_connection() {
        let catalog = embedded();
        let settings = |name: &str| Some(format!("{}-1", name.to_lowercase().replace('_', "-")));
        let mut failed = Vec::new();
        for (id, provider) in catalog.providers() {
            for model in &provider.models {
                if let Err(error) =
                    connect::connect(id, provider, &model.id, Some("key"), None, &settings)
                {
                    failed.push(format!("{id}/{}: {error}", model.id));
                }
            }
        }
        assert!(failed.is_empty(), "{failed:#?}");
    }
}
