//! One provider from the catalog, as Arachne's runner sees it.

use std::collections::BTreeSet;
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use parking_lot::Mutex;
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;
use tokio::sync::watch;
use tokio_stream::Stream;

use super::connect::{connect, provider_settings, Connection, Protocol};
use super::wire::{Frames, Prompt, Reader};
use super::{catalog, ModelEntry, ProviderEntry};
use crate::llm::events::LlmEvent;
use crate::llm::providers::error_parsing::parse_provider_error_body;
use crate::llm::providers::{
    aisdk_api_key_env, log_sse_event_body, LlmProvider, LlmStream, LlmStreamAbortHandle,
};
use crate::llm::request::{LlmError, LlmRequest};
use crate::ProviderConfig;

/// Saved with a provider's other details: where to reach it instead of its
/// usual address. For local servers on another port or computer, and proxies.
pub const ADDRESS_SETTING: &str = "BASE_URL";

const ATTEMPTS: u32 = 4;
const LONGEST_WAIT: Duration = Duration::from_secs(60);

pub struct CatalogProvider {
    id: String,
    entry: ProviderEntry,
    model: String,
    key: Option<String>,
    base_url: Option<String>,
    is_quick: bool,
}

impl CatalogProvider {
    /// `None` when the catalog does not know the provider.
    pub fn from_config(config: &ProviderConfig) -> Option<Self> {
        let id = config.name.trim().to_lowercase().replace('_', "-");
        let entry = catalog().provider(&id)?.clone();
        let filled = |text: &Option<String>| text.clone().filter(|text| !text.trim().is_empty());
        let key = filled(&config.api_key).or_else(|| {
            entry
                .key_names(&id)
                .into_iter()
                .chain(aisdk_api_key_env(&id))
                .find_map(env)
        });
        Some(Self {
            model: config.model.clone(),
            base_url: filled(&config.base_url)
                .or_else(|| provider_settings(&id).remove(ADDRESS_SETTING)),
            key,
            entry,
            id,
            is_quick: false,
        })
    }

    /// Answers with as little thinking first as the model allows.
    pub fn quick(self) -> Self {
        Self { is_quick: true, ..self }
    }

    /// Checks that the key and address are complete, without a request.
    pub fn check(&self) -> Result<(), String> {
        self.connection(&self.model).map(|_| ())
    }

    /// Whether the user has set this provider up. Some work without a key, so
    /// for those only a saved setting or a cloud sign-in counts.
    pub fn is_set_up(&self) -> bool {
        let signed_in = self.key.is_some()
            || !provider_settings(&self.id).is_empty()
            || (self.id == "amazon-bedrock"
                && ["AWS_ACCESS_KEY_ID", "AWS_PROFILE"].iter().any(|name| env(name).is_some()))
            || (self.id == "google-vertex" && env("GOOGLE_VERTEX_PROJECT").is_some());
        // A local server names its models itself, so none may be known yet.
        signed_in && self.connection("any").is_ok()
    }

    fn connection(&self, model: &str) -> Result<Connection, String> {
        let model = match model {
            "" | "default" => match self.entry.default_model() {
                Some(model) => &model.id,
                None => return Err(format!("Choose a model for {}", self.entry.name)),
            },
            model => model,
        };
        let saved = provider_settings(&self.id);
        let settings = |name: &str| env(name).or_else(|| saved.get(name).cloned());
        connect(
            &self.id,
            &self.entry,
            model,
            self.key.as_deref(),
            self.base_url.as_deref(),
            &settings,
        )
    }

    /// Asks the server which models it has. Local servers know only
    /// themselves, and most hosted ones answer as well.
    pub async fn fetch_models(&self) -> Result<Vec<String>, String> {
        let to = self.connection("any")?;
        let root = to
            .url
            .strip_suffix("/chat/completions")
            .or_else(|| to.url.strip_suffix("/responses"))
            .or_else(|| to.url.strip_suffix("/messages"))
            .ok_or_else(|| format!("{} does not list its models", self.entry.name))?;
        let http = client(to.trusted);
        let url = format!("{root}/models");
        guard(&to, &url)?;
        let mut request = http.get(&url).timeout(Duration::from_secs(10));
        for (name, value) in to.auth.sign(http, &url, &[]).await?.headers {
            request = request.header(name, value);
        }
        if to.protocol == Protocol::Messages {
            request = request.header("anthropic-version", "2023-06-01");
        }
        let response = request
            .send()
            .await
            .map_err(|_| format!("Could not reach {}", self.entry.name))?;
        if !response.status().is_success() {
            return Err(refusal(&self.entry.name, response).await);
        }
        let list: Value = response.json().await.map_err(|error| error.to_string())?;
        Ok(list["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|model| model["id"].as_str().map(str::to_string))
            .collect())
    }
}

#[async_trait]
impl LlmProvider for CatalogProvider {
    fn provider_name(&self) -> &str {
        &self.id
    }

    fn supported_models(&self) -> Vec<String> {
        if self.entry.models.is_empty() {
            return vec![self.model.clone()];
        }
        self.entry.models.iter().map(|model| model.id.clone()).collect()
    }

    fn backend_name(&self) -> &str {
        "catalog"
    }

    async fn stream(&self, request: LlmRequest) -> Result<LlmStream, LlmError> {
        let (abort_tx, abort) = LlmStreamAbortHandle::new();
        let to = self.connection(&request.model);
        let model = to.as_ref().map_or("", |to| &to.model);
        // The catalog lists GitLab and Vertex models under other names than the
        // providers use, so the request's own name comes first.
        let entry = self
            .entry
            .models
            .iter()
            .find(|entry| entry.id == request.model || entry.id == model)
            .cloned();
        let name = self.entry.name.clone();
        let answer = answer(self.id.clone(), name, to, entry, request, self.is_quick);
        Ok(LlmStream {
            events: until_aborted(answer, abort),
            abort_tx: Some(abort_tx),
        })
    }

    fn model_base_url(&self) -> Option<&str> {
        self.base_url.as_deref().or(self.entry.api.as_deref())
    }

    fn api_key(&self) -> Option<&str> {
        self.key.as_deref()
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.trim().is_empty())
}

/// Two connections: the usual one refuses addresses inside the local network,
/// because the model list comes from the internet. An address the user typed
/// may point anywhere. Neither follows redirects, which could carry the key to
/// another server.
fn client(trusted: bool) -> &'static Client {
    static OPEN: OnceLock<Client> = OnceLock::new();
    static GUARDED: OnceLock<Client> = OnceLock::new();
    let build = || {
        let client = Client::builder()
            .user_agent(concat!("arachne/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20))
            // Between two pieces of an answer. Some models think for minutes.
            .read_timeout(Duration::from_secs(600));
        let client = if trusted {
            client
        } else {
            client.dns_resolver2(crate::ssrf::SsrfPolicy::default_webfetch().resolver())
        };
        client.build().expect("the client has only valid settings")
    };
    if trusted { &OPEN } else { &GUARDED }.get_or_init(build)
}

fn guard(to: &Connection, url: &str) -> Result<(), String> {
    if to.trusted {
        return Ok(());
    }
    if !url.starts_with("https://") {
        return Err("The model list names an address without encryption".to_string());
    }
    crate::ssrf::check_url(url).map_err(|error| error.to_string())
}

type Events = Pin<Box<dyn Stream<Item = LlmEvent> + Send>>;

fn until_aborted(mut events: Events, mut abort: watch::Receiver<bool>) -> Events {
    Box::pin(async_stream::stream! {
        let mut can_abort = true;
        loop {
            tokio::select! {
                biased;
                changed = abort.changed(), if can_abort => match changed {
                    Ok(()) if *abort.borrow() => break,
                    Ok(()) => {}
                    // Nobody holds the handle any more.
                    Err(_) => can_abort = false,
                },
                event = events.next() => match event {
                    Some(event) => yield event,
                    None => break,
                },
            }
        }
    })
}

fn answer(
    id: String,
    name: String,
    to: Result<Connection, String>,
    entry: Option<ModelEntry>,
    request: LlmRequest,
    is_quick: bool,
) -> Events {
    Box::pin(async_stream::stream! {
        let fail = |message: String| LlmEvent::ProviderError { message };
        let to = match to {
            Ok(to) => to,
            Err(message) => {
                yield fail(message);
                return;
            }
        };
        let (body, quick, mut reader) = {
            let prompt = Prompt::new(&id, &to, entry.as_ref(), &request);
            let quick = is_quick.then(|| prompt.quick_body()).flatten();
            (prompt.body().to_string(), quick, Reader::new(&prompt))
        };
        let model = format!("{id}/{}", to.model);
        let quick = quick.filter(|_| !NEVER_QUICK.lock().contains(&model));
        let response = match quick {
            Some(quick) => match send(&name, &to, quick.to_string()).await {
                // The model list can be wrong about a setting, which must not cost the answer.
                Err(refused) if refused.is_about_the_request => {
                    let usual = send(&name, &to, body).await;
                    if usual.is_ok() {
                        NEVER_QUICK.lock().insert(model);
                    }
                    usual
                }
                sent => sent,
            },
            None => send(&name, &to, body).await,
        };
        let response = match response {
            Ok(response) => response,
            Err(Unsent { message, .. }) => {
                yield fail(message);
                return;
            }
        };
        let mut pieces = response.bytes_stream();
        let mut cutter = Cutter::new(to.protocol);
        let mut over = false;
        while !over {
            match pieces.next().await {
                Some(Ok(bytes)) => cutter.push(&bytes),
                Some(Err(error)) => {
                    // What arrived so far may already be the whole answer.
                    if !reader.complete {
                        yield fail(format!("{name} broke off: {}", error.without_url()));
                        return;
                    }
                    over = true;
                }
                None => {
                    cutter.finish();
                    over = true;
                }
            }
            loop {
                let read = match cutter.next() {
                    Ok(Some(Piece::End)) => {
                        reader.complete = true;
                        continue;
                    }
                    Ok(Some(Piece::Message(event, data))) => {
                        log_sse_event_body(&id, &to.model, &data.to_string());
                        reader.read(&event, &data)
                    }
                    Ok(None) => break,
                    Err(message) => Err(message),
                };
                for event in reader.take() {
                    yield event;
                }
                if let Err(message) = read {
                    yield fail(format!("{name}: {message}"));
                    return;
                }
            }
        }
        if let Err(message) = reader.end() {
            yield fail(format!("{name}: {message}"));
            return;
        }
        for event in reader.take() {
            yield event;
        }
    })
}

/// Models that refused the quick setting, so that only the first answer takes two requests.
static NEVER_QUICK: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

struct Unsent {
    message: String,
    is_about_the_request: bool,
}

impl From<String> for Unsent {
    fn from(message: String) -> Self {
        Self { message, is_about_the_request: false }
    }
}

/// Sends the request, and again when the provider is only busy.
async fn send(name: &str, to: &Connection, body: String) -> Result<Response, Unsent> {
    let http = client(to.trusted);
    let mut attempt = 1;
    loop {
        let signed = to.auth.sign(http, &to.url, body.as_bytes()).await?;
        let url = signed.url.as_deref().unwrap_or(&to.url);
        guard(to, url)?;
        let mut request = http
            .post(url)
            .header("content-type", "application/json")
            .body(body.clone());
        if to.protocol == Protocol::Messages && to.anthropic_version_in_body.is_none() {
            request = request.header("anthropic-version", "2023-06-01");
        }
        for (header, value) in &to.headers {
            request = request.header(*header, value);
        }
        for (header, value) in signed.headers {
            request = request.header(header, value);
        }
        let wait = Duration::from_secs(1 << attempt);
        let wait = match request.send().await {
            Ok(response) if response.status().is_success() => return Ok(response),
            Ok(response) => {
                let wait = asked_wait(&response).unwrap_or(wait);
                if attempt == ATTEMPTS || !is_busy(response.status()) || wait > LONGEST_WAIT {
                    let is_about_the_request = matches!(response.status().as_u16(), 400 | 422);
                    let message = refusal(name, response).await;
                    return Err(Unsent { message, is_about_the_request });
                }
                wait
            }
            Err(error) => {
                if attempt == ATTEMPTS || !error.is_connect() || to.trusted {
                    let cause = std::error::Error::source(&error)
                        .map(|cause| format!(" ({cause})"))
                        .unwrap_or_default();
                    return Err(format!("Could not reach {name}{cause}").into());
                }
                wait
            }
        };
        tracing::info!(provider = name, attempt, ?wait, "provider is busy, trying again");
        tokio::time::sleep(wait).await;
        attempt += 1;
    }
}

fn is_busy(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
}

fn asked_wait(response: &Response) -> Option<Duration> {
    let text = response.headers().get("retry-after")?.to_str().ok()?;
    text.trim().parse().ok().map(Duration::from_secs_f64)
}

async fn refusal(name: &str, response: Response) -> String {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    // Google wraps the error in a list.
    let body = body.trim().trim_start_matches('[').trim_end_matches(']');
    let message: String = parse_provider_error_body(body)
        .message
        .chars()
        .take(600)
        .collect();
    let hint = match status.as_u16() {
        401 => " Check the key.",
        402 => " The account may be out of credit.",
        _ => "",
    };
    let end = if message.is_empty() || message.ends_with(['.', '!', '?']) { "" } else { "." };
    format!("{name} refused the request ({}): {message}{end}{hint}", status.as_u16())
}

enum Piece {
    Message(String, Value),
    End,
}

/// Cuts the stream into messages. The network cuts it anywhere, also inside a
/// letter, so bytes wait here until a message is whole.
enum Cutter {
    Lines { waiting: Vec<u8>, event: String, data: String, any: bool },
    Frames(Frames),
}

impl Cutter {
    fn new(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Converse => Self::Frames(Frames::default()),
            _ => Self::Lines {
                waiting: Vec::new(),
                event: String::new(),
                data: String::new(),
                any: false,
            },
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        match self {
            Self::Lines { waiting, .. } => waiting.extend_from_slice(bytes),
            Self::Frames(frames) => frames.push(bytes),
        }
    }

    /// The last message may lack its empty line.
    fn finish(&mut self) {
        if let Self::Lines { waiting, .. } = self {
            waiting.extend_from_slice(b"\n\n");
        }
    }

    fn next(&mut self) -> Result<Option<Piece>, String> {
        let (waiting, event, data, any) = match self {
            Self::Frames(frames) => {
                return Ok(frames
                    .next()?
                    .map(|(name, data)| Piece::Message(name, data)));
            }
            Self::Lines { waiting, event, data, any } => (waiting, event, data, any),
        };
        while let Some(end) = waiting.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = waiting.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(text) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(text.strip_prefix(' ').unwrap_or(text));
            } else if let Some(text) = line.strip_prefix("event:") {
                *event = text.trim().to_string();
            } else if line.is_empty() && !data.is_empty() {
                *any = true;
                let (event, data) = (std::mem::take(event), std::mem::take(data));
                if data.trim() == "[DONE]" {
                    return Ok(Some(Piece::End));
                }
                let data = serde_json::from_str(&data)
                    .map_err(|_| format!("sent a message that is not JSON: {data:.200}"))?;
                return Ok(Some(Piece::Message(event, data)));
            } else if !*any && line.starts_with('{') {
                // A refusal with a success status comes without `data:`.
                if let Ok(whole) = serde_json::from_str(line) {
                    return Ok(Some(Piece::Message(String::new(), whole)));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_any_cut() {
        let stream = "event: a\r\ndata: {\"x\":\"é\"}\r\n\r\n: ping\n\ndata:{\"y\":2}\n\ndata: [DONE]\n\n";
        for size in 1..stream.len() {
            let mut cutter = Cutter::new(Protocol::Chat);
            let mut seen = Vec::new();
            for bytes in stream.as_bytes().chunks(size) {
                cutter.push(bytes);
                while let Some(piece) = cutter.next().unwrap() {
                    seen.push(match piece {
                        Piece::Message(event, data) => format!("{event}{data}"),
                        Piece::End => "end".to_string(),
                    });
                }
            }
            assert_eq!(seen, ["a{\"x\":\"é\"}", "{\"y\":2}", "end"], "cut at {size}");
        }
    }
}
