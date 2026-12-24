//! Which address and protocol a model needs.
//!
//! The rules follow OpenCode's: the catalog names a JavaScript package per
//! model, and each package stands for one protocol with one default address.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::credentials::Auth;
use super::ProviderEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Protocol {
    /// OpenAI Chat Completions, which most providers copy.
    Chat,
    /// OpenAI Responses.
    Responses,
    /// Anthropic Messages.
    Messages,
    /// Google `streamGenerateContent`.
    Gemini,
    /// Amazon Bedrock Converse.
    Converse,
    /// IBM watsonx, which wraps Chat Completions.
    Watsonx,
    /// SAP AI Core orchestration, which wraps Chat Completions.
    SapOrchestration,
}

#[derive(Debug, Clone)]
pub(super) struct Connection {
    pub protocol: Protocol,
    /// The complete address for a streaming request.
    pub url: String,
    pub auth: Auth,
    pub headers: Vec<(&'static str, String)>,
    /// The name the provider itself uses for the model.
    pub model: String,
    /// The user typed this address or runs the server, so it may be local.
    pub trusted: bool,
    /// Bedrock and Vertex want the version inside the body.
    pub anthropic_version_in_body: Option<&'static str>,
    pub watsonx_project: Option<String>,
}

/// Looks up a value such as an account id: environment first, then what the
/// user saved.
pub(super) type Settings<'a> = &'a dyn Fn(&str) -> Option<String>;

pub(super) fn connect(
    id: &str,
    provider: &ProviderEntry,
    model_id: &str,
    key: Option<&str>,
    base_url: Option<&str>,
    settings: Settings,
) -> Result<Connection, String> {
    let model = provider.models.iter().find(|entry| entry.id == model_id);
    let npm = model
        .and_then(|model| model.npm.as_deref())
        .unwrap_or(&provider.npm);
    let shape = model.and_then(|model| model.shape.as_deref());
    let base_url = base_url.map(str::trim).filter(|url| !url.is_empty());
    let need_key = || {
        key.map(str::to_string)
            .ok_or_else(|| format!("{} needs an API key", provider.name))
    };
    let need = |name: &str| settings(name).ok_or_else(|| format!("{} needs {name}", provider.name));

    let mut to = Connection {
        protocol: protocol_of(npm, shape),
        url: String::new(),
        auth: Auth::None,
        headers: Vec::new(),
        model: model_id.to_string(),
        trusted: base_url.is_some() || provider.is_local(),
        anthropic_version_in_body: None,
        watsonx_project: None,
    };

    // The clouds first: their address and sign-in do not come from the catalog.
    match npm {
        "@ai-sdk/amazon-bedrock" => {
            let region = aws_region(settings);
            let root = base_url.map(str::to_string).unwrap_or_else(|| {
                format!("https://bedrock-runtime.{region}.amazonaws.com")
            });
            to.url = format!(
                "{}/model/{}/converse-stream",
                trim(&root),
                encode(model_id)
            );
            to.auth = Auth::Aws {
                region,
                service: "bedrock",
                token: key.map(str::to_string),
            };
            return Ok(to);
        }
        "@ai-sdk/google-vertex" | "@ai-sdk/google-vertex/anthropic" => {
            return vertex(to, npm.ends_with("anthropic"), model_id, key, base_url, settings);
        }
        "ai-gateway-provider" => return cloudflare_gateway(to, model_id, need_key()?, base_url, settings),
        "gitlab-ai-provider" => return gitlab(to, model_id, need_key()?, settings),
        "watsonx-ai-provider" => {
            let root = base_url
                .map(str::to_string)
                .or_else(|| settings("WATSONX_AI_BASE_URL"))
                .unwrap_or_else(|| "https://us-south.ml.cloud.ibm.com".to_string());
            to.url = format!("{}/ml/v1/text/chat_stream?version=2026-04-20", trim(&root));
            to.auth = Auth::Ibm { key: need_key()? };
            to.watsonx_project = Some(need("WATSONX_AI_PROJECT_ID")?);
            return Ok(to);
        }
        "@jerome-benoit/sap-ai-provider-v2" => {
            // The service key names the address, so it is filled in on sign-in.
            to.auth = Auth::Sap {
                service_key: need_key()?,
                deployment: settings("AICORE_DEPLOYMENT_ID"),
                resource_group: settings("AICORE_RESOURCE_GROUP")
                    .unwrap_or_else(|| "default".to_string()),
            };
            return Ok(to);
        }
        _ => {}
    }

    let catalog_address = model
        .and_then(|model| model.api.as_deref())
        // Vercel's own protocol lives here. Its OpenAI address serves the same models.
        .filter(|address| !address.ends_with("/v4/ai"))
        .or(provider.api.as_deref());
    let root = match (base_url, catalog_address) {
        (Some(url), _) => url.to_string(),
        (None, Some(template)) => fill(template, &provider.name, settings)?,
        (None, None) => match default_address(npm) {
            Some(address) => address.to_string(),
            None if npm == "@ai-sdk/azure" => format!(
                "https://{}.openai.azure.com/openai/v1",
                azure_resource(&need("AZURE_RESOURCE_NAME")?)?
            ),
            None => return Err(format!("{} needs an address", provider.name)),
        },
    };
    let root = trim(&root);

    if npm == "@ai-sdk/amazon-bedrock/mantle" {
        to.url = endpoint(root, "responses");
        to.auth = Auth::Aws {
            region: aws_region(settings),
            service: "bedrock-mantle",
            token: key.map(str::to_string),
        };
        return Ok(to);
    }
    if id == "google-vertex" {
        // Open models that Vertex serves in OpenAI's format.
        to.url = if npm == "@ai-sdk/mistral" {
            format!("{root}/{}:streamRawPredict", encode(model_id))
        } else {
            endpoint(root, "chat/completions")
        };
        to.auth = Auth::Google;
        return Ok(to);
    }

    to.url = match to.protocol {
        Protocol::Responses => endpoint(root, "responses"),
        Protocol::Messages => endpoint(root, "messages"),
        Protocol::Gemini => gemini_endpoint(root, model_id),
        _ => endpoint(root, "chat/completions"),
    };
    if npm == "@ai-sdk/azure" {
        to.url.push_str("?api-version=v1");
    }

    // OpenAI's and Anthropic's models pass through the gateway unchanged, under
    // their makers' names. The key opens the gateway, not the maker's account.
    if id == "cloudflare-ai-gateway" {
        if let Some((maker, name)) = model_id.split_once('/') {
            to.model = match maker {
                "anthropic" => name.replace('.', "-"),
                _ => name.to_string(),
            };
        }
        to.auth = Auth::Header("cf-aig-authorization", format!("Bearer {}", need_key()?));
        return Ok(to);
    }

    let local = provider.is_local();
    to.auth = match key {
        // Local servers rarely ask for a key, and QVAC accepts any.
        None if local && npm == "@qvac/ai-sdk-provider" => Auth::Bearer("qvac".to_string()),
        None if to.trusted => Auth::None,
        None => return Err(format!("{} needs an API key", provider.name)),
        Some(key) => {
            let key = key.to_string();
            match (id, to.protocol) {
                ("azure", Protocol::Responses | Protocol::Chat) => Auth::Header("api-key", key),
                ("databricks" | "github-copilot", _) => Auth::Bearer(key),
                (_, Protocol::Messages) => Auth::Header("x-api-key", key),
                (_, Protocol::Gemini) => Auth::Header("x-goog-api-key", key),
                _ => Auth::Bearer(key),
            }
        }
    };
    if id == "github-copilot" {
        to.headers.push(("X-GitHub-Api-Version", "2026-08-01".into()));
        to.headers.push(("Openai-Intent", "conversation-edits".into()));
    }
    Ok(to)
}

fn protocol_of(npm: &str, shape: Option<&str>) -> Protocol {
    match (npm, shape) {
        (_, Some("completions")) => Protocol::Chat,
        (_, Some("responses")) => Protocol::Responses,
        ("@ai-sdk/openai" | "@ai-sdk/azure" | "@ai-sdk/xai" | "@ai-sdk/amazon-bedrock/mantle", _) => {
            Protocol::Responses
        }
        ("@ai-sdk/anthropic" | "@ai-sdk/google-vertex/anthropic", _) => Protocol::Messages,
        ("@ai-sdk/google" | "@ai-sdk/google-vertex", _) => Protocol::Gemini,
        ("@ai-sdk/amazon-bedrock", _) => Protocol::Converse,
        ("watsonx-ai-provider", _) => Protocol::Watsonx,
        ("@jerome-benoit/sap-ai-provider-v2", _) => Protocol::SapOrchestration,
        _ => Protocol::Chat,
    }
}

fn default_address(npm: &str) -> Option<&'static str> {
    Some(match npm {
        "@ai-sdk/openai" => "https://api.openai.com/v1",
        "@ai-sdk/anthropic" => "https://api.anthropic.com/v1",
        "@ai-sdk/google" => "https://generativelanguage.googleapis.com/v1beta",
        "@ai-sdk/groq" => "https://api.groq.com/openai/v1",
        "@ai-sdk/xai" => "https://api.x.ai/v1",
        "@ai-sdk/cerebras" => "https://api.cerebras.ai/v1",
        "@ai-sdk/togetherai" => "https://api.together.xyz/v1",
        "@ai-sdk/deepinfra" => "https://api.deepinfra.com/v1/openai",
        "@ai-sdk/perplexity" => "https://api.perplexity.ai",
        "@ai-sdk/mistral" => "https://api.mistral.ai/v1",
        "@ai-sdk/cohere" => "https://api.cohere.ai/compatibility/v1",
        "@openrouter/ai-sdk-provider" => "https://openrouter.ai/api/v1",
        "@ai-sdk/gateway" => "https://ai-gateway.vercel.sh/v1",
        "venice-ai-sdk-provider" => "https://api.venice.ai/api/v1",
        "@aihubmix/ai-sdk-provider" => "https://aihubmix.com/v1",
        "@saladtechnologies-oss/ai-sdk-provider" => "https://ai.salad.cloud/v1",
        "@qvac/ai-sdk-provider" => "http://127.0.0.1:11435/v1",
        _ => return None,
    })
}

fn vertex(
    mut to: Connection,
    claude: bool,
    model: &str,
    key: Option<&str>,
    base_url: Option<&str>,
    settings: Settings,
) -> Result<Connection, String> {
    let location = settings("GOOGLE_VERTEX_LOCATION").unwrap_or_else(|| "global".to_string());
    let publisher = if claude { "anthropic" } else { "google" };
    let method = if claude {
        to.anthropic_version_in_body = Some("vertex-2023-10-16");
        "streamRawPredict"
    } else {
        "streamGenerateContent?alt=sse"
    };
    // An API key is Google's quick start for Gemini. It needs no project.
    if let (Some(key), false) = (key, claude) {
        let root = base_url.unwrap_or("https://aiplatform.googleapis.com/v1");
        to.url = format!(
            "{}/publishers/google/models/{}:{method}",
            trim(root),
            encode(model)
        );
        to.auth = Auth::Header("x-goog-api-key", key.to_string());
        return Ok(to);
    }
    let root = match base_url {
        Some(url) => url.to_string(),
        None => format!(
            "https://{}/v1/projects/{}/locations/{}",
            vertex_host(&location),
            encode(&vertex_project(settings)?),
            encode(&location)
        ),
    };
    to.url = format!(
        "{}/publishers/{publisher}/models/{}:{method}",
        trim(&root),
        encode(model.trim_end_matches("@default"))
    );
    to.auth = Auth::Google;
    Ok(to)
}

fn vertex_project(settings: Settings) -> Result<String, String> {
    [
        "GOOGLE_VERTEX_PROJECT",
        "GOOGLE_CLOUD_PROJECT",
        "GCP_PROJECT",
        "GCLOUD_PROJECT",
    ]
    .iter()
    .find_map(|name| settings(name))
    .ok_or_else(|| "Vertex needs GOOGLE_VERTEX_PROJECT".to_string())
}

fn vertex_host(location: &str) -> String {
    match location {
        "global" => "aiplatform.googleapis.com".to_string(),
        "us" | "eu" => format!("aiplatform.{location}.rep.googleapis.com"),
        _ => format!("{location}-aiplatform.googleapis.com"),
    }
}

fn cloudflare_gateway(
    mut to: Connection,
    model: &str,
    key: String,
    base_url: Option<&str>,
    settings: Settings,
) -> Result<Connection, String> {
    let gateway = settings("CLOUDFLARE_GATEWAY_ID").unwrap_or_else(|| "default".to_string());
    let root = match base_url {
        Some(url) => url.to_string(),
        None => format!(
            "https://api.cloudflare.com/client/v4/accounts/{}/ai/v1",
            encode(
                &settings("CLOUDFLARE_ACCOUNT_ID")
                    .ok_or("Cloudflare AI Gateway needs CLOUDFLARE_ACCOUNT_ID")?
            )
        ),
    };
    to.url = endpoint(trim(&root), "chat/completions");
    to.headers.push(("cf-aig-gateway-id", gateway));
    to.auth = Auth::Bearer(key);
    to.model = model.trim_start_matches("workers-ai/").to_string();
    Ok(to)
}

/// GitLab lends a short-lived token for its gateway, which speaks each
/// vendor's own protocol.
fn gitlab(
    mut to: Connection,
    model: &str,
    token: String,
    settings: Settings,
) -> Result<Connection, String> {
    let name = model
        .strip_prefix("duo-chat-")
        .ok_or_else(|| format!("GitLab's {model} runs on GitLab's own agent, not here"))?;
    let gateway =
        settings("GITLAB_AI_GATEWAY_URL").unwrap_or_else(|| "https://cloud.gitlab.com".into());
    let proxy = format!("{}/ai/v1/proxy", trim(&with_scheme(&gateway)));
    if let Some(version) = name.strip_prefix("gpt-") {
        // The names use dashes where OpenAI uses a dot: gpt-5-4-mini is gpt-5.4-mini.
        let mut parts = version.splitn(2, '-');
        let major = parts.next().unwrap_or_default();
        let rest = parts.next().unwrap_or_default();
        let minor = rest.split('-').next().unwrap_or_default();
        let numbered = !minor.is_empty() && minor.bytes().all(|byte| byte.is_ascii_digit());
        let plain = match (numbered, rest.is_empty()) {
            (_, true) => format!("gpt-{major}"),
            (true, _) => format!("gpt-{major}.{rest}"),
            (false, _) => format!("gpt-{major}-{rest}"),
        };
        let (dated, chat) = match plain.as_str() {
            "gpt-5.1" => ("gpt-5.1-2025-11-13", true),
            "gpt-5.2" => ("gpt-5.2-2025-12-11", true),
            "gpt-5.4" => ("gpt-5.4-2026-03-05", true),
            "gpt-5.5" => ("gpt-5.5-2026-04-23", true),
            "gpt-5-mini" => ("gpt-5-mini-2025-08-07", true),
            "gpt-5.4-mini" | "gpt-5.4-nano" => (plain.as_str(), true),
            other => (other, false),
        };
        to.model = dated.to_string();
        to.protocol = if chat { Protocol::Chat } else { Protocol::Responses };
        let path = if chat { "chat/completions" } else { "responses" };
        to.url = format!("{proxy}/openai/v1/{path}");
    } else if name.starts_with("gemini-") {
        to.model = name.to_string();
        to.protocol = Protocol::Gemini;
        to.url = gemini_endpoint(
            &format!("{proxy}/vertex-ai/v1/projects/gitlab/locations/global/publishers/google"),
            name,
        );
    } else {
        to.model = match name {
            "opus-4-5" => "claude-opus-4-5-20251101".to_string(),
            "sonnet-4-5" => "claude-sonnet-4-5-20250929".to_string(),
            "haiku-4-5" => "claude-haiku-4-5-20251001".to_string(),
            other => format!("claude-{other}"),
        };
        to.protocol = Protocol::Messages;
        to.url = format!("{proxy}/anthropic/v1/messages");
    }
    to.auth = Auth::Gitlab {
        instance: with_scheme(
            &settings("GITLAB_INSTANCE_URL").unwrap_or_else(|| "https://gitlab.com".into()),
        ),
        token,
    };
    Ok(to)
}

fn aws_region(settings: Settings) -> String {
    settings("AWS_REGION")
        .or_else(|| settings("AWS_DEFAULT_REGION"))
        .unwrap_or_else(|| "us-east-1".to_string())
}

/// The name becomes part of the host, so it must not contain anything that
/// could point the key somewhere else.
fn azure_resource(name: &str) -> Result<&str, String> {
    let letters = |c: char| c.is_ascii_alphanumeric() || c == '-';
    if !name.is_empty() && name.chars().all(letters) && !name.starts_with('-') {
        Ok(name)
    } else {
        Err("AZURE_RESOURCE_NAME is the name of the resource, not its address".to_string())
    }
}

/// Fills `${NAME}` parts of a catalog address.
fn fill(template: &str, provider: &str, settings: Settings) -> Result<String, String> {
    let mut address = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        let end = rest[start..]
            .find('}')
            .ok_or_else(|| format!("{provider} has a broken address in the model list"))?
            + start;
        let name = &rest[start + 2..end];
        address.push_str(&rest[..start]);
        let value = match name {
            "AWS_REGION" => aws_region(settings),
            "GOOGLE_VERTEX_PROJECT" => vertex_project(settings)?,
            "GOOGLE_VERTEX_LOCATION" => {
                settings(name).unwrap_or_else(|| "global".to_string())
            }
            "GOOGLE_VERTEX_ENDPOINT" => vertex_host(
                &settings("GOOGLE_VERTEX_LOCATION").unwrap_or_else(|| "global".to_string()),
            ),
            _ => settings(name).ok_or_else(|| format!("{provider} needs {name}"))?,
        };
        let value = trim(value.trim());
        let value = if start == 0 && address.is_empty() {
            with_scheme(value)
        } else {
            // People copy the whole address out of their browser.
            value
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .to_string()
        };
        // A host, account or project never holds these. They would move the
        // key to another server.
        if value.is_empty() || value.contains(['@', '?', '#', '\\', ' ']) {
            return Err(format!("{name} is not valid"));
        }
        address.push_str(&value);
        rest = &rest[end + 1..];
    }
    address.push_str(rest);
    Ok(address)
}

fn with_scheme(address: &str) -> String {
    if address.contains("://") {
        address.to_string()
    } else {
        format!("https://{address}")
    }
}

fn trim(address: &str) -> &str {
    address.trim_end_matches('/')
}

fn endpoint(root: &str, path: &str) -> String {
    crate::llm::providers::openai_compatible_endpoint_url(root, path)
}

fn gemini_endpoint(root: &str, model: &str) -> String {
    format!(
        "{root}/models/{}:streamGenerateContent?alt=sse",
        encode(model)
    )
}

pub(super) fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// Names from the catalog's `env` list that set up the address, not the key.
fn is_setup_name(name: &str) -> bool {
    const ENDINGS: [&str; 12] = [
        "_ACCOUNT",
        "_ACCOUNT_ID",
        "_HOST",
        "_RESOURCE_NAME",
        "_REGION",
        "_PROJECT",
        "_PROJECT_ID",
        "_PRODUCT_ID",
        "_LOCATION",
        "_GATEWAY_ID",
        "_BASE_URL",
        "_CREDENTIALS",
    ];
    ENDINGS.iter().any(|ending| name.ends_with(ending))
}

impl ProviderEntry {
    /// The environment variables that may hold the key.
    pub fn key_names(&self, id: &str) -> Vec<&str> {
        match id {
            // The access key pair is read by the AWS signing code.
            "amazon-bedrock" => return vec!["AWS_BEARER_TOKEN_BEDROCK"],
            "google-vertex" => return vec!["GOOGLE_VERTEX_API_KEY"],
            "snowflake-cortex" => return vec!["SNOWFLAKE_CORTEX_TOKEN", "SNOWFLAKE_CORTEX_PAT"],
            "cloudflare-workers-ai" => {
                return vec![
                    "CLOUDFLARE_API_KEY",
                    "CLOUDFLARE_WORKERS_AI_TOKEN",
                    "CLOUDFLARE_API_TOKEN",
                ]
            }
            _ => {}
        }
        self.env
            .iter()
            .map(String::as_str)
            .filter(|name| self.env.len() == 1 || !is_setup_name(name))
            .collect()
    }

    /// What the user must fill in besides the key.
    pub fn setting_names(&self, id: &str) -> Vec<&str> {
        match id {
            "amazon-bedrock" => vec!["AWS_REGION"],
            "google-vertex" => vec!["GOOGLE_VERTEX_PROJECT", "GOOGLE_VERTEX_LOCATION"],
            _ if self.env.len() == 1 => Vec::new(),
            _ => self
                .env
                .iter()
                .map(String::as_str)
                .filter(|name| is_setup_name(name))
                .collect(),
        }
    }

    /// Whether the provider can work without a stored key.
    pub fn key_is_optional(&self, id: &str) -> bool {
        self.is_local() || matches!(id, "amazon-bedrock" | "google-vertex" | "litellm")
    }
}

type SavedSettings = BTreeMap<String, BTreeMap<String, String>>;

fn settings_file() -> PathBuf {
    crate::paths::config_dir().join("provider-settings.json")
}

fn saved_settings() -> SavedSettings {
    std::fs::read(settings_file())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Address parts the user saved for a provider, such as an account id. Keys
/// do not belong here: they stay with the provider's other sign-in data.
pub fn provider_settings(provider: &str) -> BTreeMap<String, String> {
    saved_settings().remove(provider).unwrap_or_default()
}

/// Saves one address part. An empty value removes it.
pub fn save_provider_setting(provider: &str, name: &str, value: &str) -> Result<(), String> {
    let mut all = saved_settings();
    let own = all.entry(provider.to_string()).or_default();
    match value.trim() {
        "" => own.remove(name),
        value => own.insert(name.to_string(), value.to_string()),
    };
    let file = settings_file();
    let folder = file.parent().expect("the settings file has a folder");
    std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    let text = serde_json::to_string_pretty(&all).map_err(|error| error.to_string())?;
    std::fs::write(&file, text).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::providers::catalog::catalog;

    fn to(id: &str, model: &str, set: &[(&str, &str)]) -> Result<Connection, String> {
        let list = catalog();
        let settings = |name: &str| {
            set.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        };
        connect(id, list.provider(id).unwrap(), model, Some("key"), None, &settings)
    }

    #[test]
    fn picks_the_protocol_and_address_per_model() {
        let google = to("google", "gemini-3.8-flash", &[]).unwrap();
        assert_eq!(google.protocol, Protocol::Gemini);
        assert_eq!(
            google.url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.8-flash:streamGenerateContent?alt=sse"
        );
        let claude = to("azure", "claude-opus-5-5", &[("AZURE_RESOURCE_NAME", "shop")]).unwrap();
        assert_eq!(claude.protocol, Protocol::Messages);
        assert_eq!(
            claude.url,
            "https://shop.services.ai.azure.com/anthropic/v1/messages"
        );
        let vertex = to(
            "google-vertex",
            "claude-opus-5-5@default",
            &[("GOOGLE_VERTEX_PROJECT", "p"), ("GOOGLE_VERTEX_LOCATION", "eu")],
        )
        .unwrap();
        assert_eq!(
            vertex.url,
            "https://aiplatform.eu.rep.googleapis.com/v1/projects/p/locations/eu/publishers/anthropic/models/claude-opus-5-5:streamRawPredict"
        );
    }

    #[test]
    fn gitlab_names_become_the_vendors_names() {
        for (name, vendor) in [
            ("duo-chat-gpt-5-4-mini", "gpt-5.4-mini"),
            ("duo-chat-gpt-6-luna", "gpt-6-luna"),
            ("duo-chat-gpt-5-3-codex", "gpt-5.3-codex"),
            ("duo-chat-gpt-5-mini", "gpt-5-mini-2025-08-07"),
            ("duo-chat-haiku-4-5", "claude-haiku-4-5-20251001"),
            ("duo-chat-opus-5-5", "claude-opus-5-5"),
        ] {
            assert_eq!(to("gitlab", name, &[]).unwrap().model, vendor);
        }
    }

    #[test]
    fn an_address_part_cannot_redirect_the_key() {
        let host = |value| to("databricks", "x", &[("DATABRICKS_HOST", value)]);
        assert_eq!(
            host("https://a.cloud.databricks.com/").unwrap().url,
            "https://a.cloud.databricks.com/ai-gateway/mlflow/v1/chat/completions"
        );
        assert!(host("a@evil.example").is_err());
        assert!(to("azure", "gpt-5.4", &[("AZURE_RESOURCE_NAME", "evil.example/")]).is_err());
    }
}
