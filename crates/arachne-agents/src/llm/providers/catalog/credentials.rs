//! Sign-in for providers that need more than a key in a header.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::Engine;
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub(super) enum Auth {
    None,
    Bearer(String),
    Header(&'static str, String),
    /// A Bedrock API key, or the usual AWS access keys.
    Aws {
        region: String,
        service: &'static str,
        token: Option<String>,
    },
    /// Google application default credentials.
    Google,
    Ibm {
        key: String,
    },
    Gitlab {
        instance: String,
        token: String,
    },
    Sap {
        service_key: String,
        deployment: Option<String>,
        resource_group: String,
    },
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::None => "None",
            Self::Bearer(_) => "Bearer",
            Self::Header(name, _) => name,
            Self::Aws { .. } => "Aws",
            Self::Google => "Google",
            Self::Ibm { .. } => "Ibm",
            Self::Gitlab { .. } => "Gitlab",
            Self::Sap { .. } => "Sap",
        })
    }
}

#[derive(Default)]
pub(super) struct Signed {
    pub headers: Vec<(String, String)>,
    /// SAP tells the address only after sign-in.
    pub url: Option<String>,
}

impl Signed {
    fn bearer(token: &str) -> Self {
        Self {
            headers: vec![("authorization".into(), format!("Bearer {token}"))],
            url: None,
        }
    }
}

impl Auth {
    pub async fn sign(&self, http: &Client, url: &str, body: &[u8]) -> Result<Signed, String> {
        match self {
            Self::None => Ok(Signed::default()),
            Self::Bearer(token) => Ok(Signed::bearer(token)),
            Self::Header(name, value) => Ok(Signed {
                headers: vec![(name.to_string(), value.clone())],
                url: None,
            }),
            Self::Aws {
                token: Some(token), ..
            } => Ok(Signed::bearer(token)),
            Self::Aws {
                region, service, ..
            } => {
                let keys = AwsKeys::find()?;
                let now = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
                Ok(Signed {
                    headers: keys.sign(url, body, region, service, &now)?,
                    url: None,
                })
            }
            Self::Google => Ok(Signed::bearer(&google_token(http).await?)),
            Self::Ibm { key } => {
                let form = [
                    ("grant_type", "urn:ibm:params:oauth:grant-type:apikey"),
                    ("apikey", key),
                ];
                let token = cached(key, || {
                    token_request(http, "https://iam.cloud.ibm.com/identity/token", &form, None)
                })
                .await?;
                Ok(Signed::bearer(&token))
            }
            Self::Gitlab { instance, token } => gitlab(http, instance, token).await,
            Self::Sap {
                service_key,
                deployment,
                resource_group,
            } => sap(http, service_key, deployment.as_deref(), resource_group).await,
        }
    }
}

/// Keeps tokens until shortly before they expire. The cache key is a hash, so
/// the credentials themselves are not held twice.
async fn cached<F, Fut>(credential: &str, fetch: F) -> Result<String, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(String, u64), String>>,
{
    static TOKENS: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    let tokens = TOKENS.get_or_init(Default::default);
    let key = hex(&Sha256::digest(credential));
    if let Some((token, until)) = tokens.lock().get(&key) {
        if *until > Instant::now() {
            return Ok(token.clone());
        }
    }
    let (token, seconds) = fetch().await?;
    let until = Instant::now() + Duration::from_secs(seconds.saturating_sub(120));
    tokens.lock().insert(key, (token.clone(), until));
    Ok(token)
}

async fn json_reply(request: reqwest::RequestBuilder, who: &str) -> Result<Value, String> {
    let response = request
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|error| format!("Could not reach {who}: {}", error.without_url()))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let start: String = text.chars().take(300).collect();
        return Err(format!("{who} refused the sign-in ({status}): {start}"));
    }
    serde_json::from_str(&text).map_err(|_| format!("{who} sent an unexpected sign-in reply"))
}

async fn token_request(
    http: &Client,
    url: &str,
    form: &[(&str, &str)],
    basic: Option<(&str, &str)>,
) -> Result<(String, u64), String> {
    let mut request = http.post(url).form(form);
    if let Some((name, password)) = basic {
        request = request.basic_auth(name, Some(password));
    }
    let host = url.split('/').nth(2).unwrap_or(url);
    let reply = json_reply(request, host).await?;
    let token = reply["access_token"]
        .as_str()
        .ok_or_else(|| format!("{host} sent no access token"))?;
    Ok((
        token.to_string(),
        reply["expires_in"].as_u64().unwrap_or(600),
    ))
}

async fn google_token(http: &Client) -> Result<String, String> {
    if let Some(token) = env("GOOGLE_VERTEX_ACCESS_TOKEN") {
        return Ok(token);
    }
    let file = env("GOOGLE_APPLICATION_CREDENTIALS")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let folder = if cfg!(windows) {
                std::path::PathBuf::from(env("APPDATA")?).join("gcloud")
            } else {
                std::path::PathBuf::from(env("HOME")?).join(".config/gcloud")
            };
            Some(folder.join("application_default_credentials.json"))
        })
        .ok_or("Could not find the Google sign-in")?;
    let text = std::fs::read_to_string(&file).map_err(|_| {
        "Not signed in to Google. Run `gcloud auth application-default login`, \
         or set GOOGLE_APPLICATION_CREDENTIALS to a service account file."
            .to_string()
    })?;
    let saved: Value =
        serde_json::from_str(&text).map_err(|_| "The Google sign-in file is damaged")?;
    let field = |name: &str| saved[name].as_str().unwrap_or_default().to_string();
    cached(&text, || async {
        match saved["type"].as_str() {
            Some("authorized_user") => {
                let form = [
                    ("grant_type", "refresh_token"),
                    ("client_id", &field("client_id")),
                    ("client_secret", &field("client_secret")),
                    ("refresh_token", &field("refresh_token")),
                ];
                token_request(http, "https://oauth2.googleapis.com/token", &form, None).await
            }
            Some("service_account") => {
                let assertion = google_assertion(
                    &field("client_email"),
                    &field("private_key"),
                    chrono::Utc::now().timestamp(),
                )?;
                let form = [
                    ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                    ("assertion", assertion.as_str()),
                ];
                token_request(http, "https://oauth2.googleapis.com/token", &form, None).await
            }
            other => Err(format!(
                "Google sign-ins of type {} are not supported. Use a service account.",
                other.unwrap_or("unknown")
            )),
        }
    })
    .await
}

fn google_assertion(email: &str, private_key: &str, now: i64) -> Result<String, String> {
    let url_safe = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let der: String = private_key
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .map(str::trim)
        .collect();
    let bad = |_| "The Google service account key is damaged".to_string();
    let der = base64::engine::general_purpose::STANDARD
        .decode(der)
        .map_err(|error| bad(error.to_string()))?;
    let key = ring::signature::RsaKeyPair::from_pkcs8(&der)
        .map_err(|error| bad(error.to_string()))?;
    let claims = json!({
        "iss": email,
        "scope": "https://www.googleapis.com/auth/cloud-platform",
        "aud": "https://oauth2.googleapis.com/token",
        "iat": now,
        "exp": now + 3600,
    });
    let signed = format!(
        "{}.{}",
        url_safe.encode(r#"{"alg":"RS256","typ":"JWT"}"#),
        url_safe.encode(claims.to_string())
    );
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .map_err(|error| bad(error.to_string()))?;
    Ok(format!("{signed}.{}", url_safe.encode(signature)))
}

async fn gitlab(http: &Client, instance: &str, token: &str) -> Result<Signed, String> {
    let url = format!(
        "{}/api/v4/ai/third_party_agents/direct_access",
        instance.trim_end_matches('/')
    );
    let access = cached(&format!("{instance}\n{token}"), || async {
        let request = http
            .post(url)
            .bearer_auth(token)
            .json(&json!({ "feature_flags": {} }));
        // GitLab does not say when it expires. Its own client keeps it 25 minutes.
        Ok((json_reply(request, "GitLab").await?.to_string(), 27 * 60))
    })
    .await?;
    let access: Value = serde_json::from_str(&access).map_err(|error| error.to_string())?;
    let mut signed = Signed::bearer(
        access["token"]
            .as_str()
            .ok_or("GitLab sent no gateway token")?,
    );
    for (name, value) in access["headers"].as_object().into_iter().flatten() {
        if let (Some(value), false) = (value.as_str(), name.eq_ignore_ascii_case("x-api-key")) {
            signed.headers.push((name.clone(), value.to_string()));
        }
    }
    Ok(signed)
}

async fn sap(
    http: &Client,
    service_key: &str,
    deployment: Option<&str>,
    group: &str,
) -> Result<Signed, String> {
    let key: Value = serde_json::from_str(service_key)
        .map_err(|_| "The SAP AI Core key is the whole service key, in JSON")?;
    let part = |value: &Value| value.as_str().map(|text| text.trim_end_matches('/').to_string());
    let (Some(api), Some(login), Some(client), Some(secret)) = (
        part(&key["serviceurls"]["AI_API_URL"]),
        part(&key["url"]),
        part(&key["clientid"]),
        part(&key["clientsecret"]),
    ) else {
        return Err("The SAP AI Core service key is not complete".to_string());
    };
    let token = cached(service_key, || async {
        let form = [("grant_type", "client_credentials")];
        let url = format!("{login}/oauth/token");
        token_request(http, &url, &form, Some((&client, &secret))).await
    })
    .await?;
    let deployment = match deployment {
        Some(id) => id.to_string(),
        None => {
            cached(&format!("{service_key}\n{group}"), || async {
                let request = http
                    .get(format!(
                        "{api}/v2/lm/deployments?scenarioId=orchestration&status=RUNNING"
                    ))
                    .bearer_auth(&token)
                    .header("ai-resource-group", group);
                let list = json_reply(request, "SAP AI Core").await?;
                let id = list["resources"][0]["id"]
                    .as_str()
                    .ok_or("SAP AI Core has no running orchestration deployment")?;
                Ok((id.to_string(), 60 * 60))
            })
            .await?
        }
    };
    let mut signed = Signed::bearer(&token);
    signed
        .headers
        .push(("ai-resource-group".into(), group.to_string()));
    signed.url = Some(format!(
        "{api}/v2/inference/deployments/{}/v2/completion",
        super::connect::encode(&deployment)
    ));
    Ok(signed)
}

struct AwsKeys {
    id: String,
    secret: String,
    session: Option<String>,
}

impl AwsKeys {
    fn find() -> Result<Self, String> {
        if let (Some(id), Some(secret)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
            return Ok(Self {
                id,
                secret,
                session: env("AWS_SESSION_TOKEN"),
            });
        }
        let file = env("AWS_SHARED_CREDENTIALS_FILE")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                let home = env(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
                Some(std::path::PathBuf::from(home).join(".aws/credentials"))
            });
        let profile = env("AWS_PROFILE").unwrap_or_else(|| "default".to_string());
        file.and_then(|file| std::fs::read_to_string(file).ok())
            .and_then(|text| Self::from_profile(&text, &profile))
            .ok_or_else(|| {
                "Amazon Bedrock needs a Bedrock API key, AWS_ACCESS_KEY_ID and \
                 AWS_SECRET_ACCESS_KEY, or a profile in ~/.aws/credentials"
                    .to_string()
            })
    }

    fn from_profile(text: &str, profile: &str) -> Option<Self> {
        let header = format!("[{profile}]");
        let values: HashMap<&str, &str> = text
            .lines()
            .map(str::trim)
            .skip_while(|line| *line != header)
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .filter_map(|line| line.split_once('='))
            .map(|(name, value)| (name.trim(), value.trim()))
            .collect();
        Some(Self {
            id: values.get("aws_access_key_id")?.to_string(),
            secret: values.get("aws_secret_access_key")?.to_string(),
            session: values.get("aws_session_token").map(|text| text.to_string()),
        })
    }

    /// AWS Signature Version 4 for a JSON POST.
    fn sign(
        &self,
        url: &str,
        body: &[u8],
        region: &str,
        service: &str,
        now: &str,
    ) -> Result<Vec<(String, String)>, String> {
        let url = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
        let mut host = url.host_str().unwrap_or_default().to_string();
        if let Some(port) = url.port() {
            host = format!("{host}:{port}");
        }
        // The path is signed encoded once more than it is sent.
        let path: Vec<String> = url.path().split('/').map(super::connect::encode).collect();
        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("host".to_string(), host),
            ("x-amz-date".to_string(), now.to_string()),
        ];
        if let Some(session) = &self.session {
            headers.push(("x-amz-security-token".to_string(), session.clone()));
        }
        let lines: String = headers
            .iter()
            .map(|(name, value)| format!("{name}:{value}\n"))
            .collect();
        let names: Vec<&str> = headers.iter().map(|(name, _)| name.as_str()).collect();
        let names = names.join(";");
        let request = format!(
            "POST\n{}\n{}\n{lines}\n{names}\n{}",
            path.join("/"),
            url.query().unwrap_or_default(),
            hex(&Sha256::digest(body))
        );
        let day = &now[..8];
        let scope = format!("{day}/{region}/{service}/aws4_request");
        let text = format!(
            "AWS4-HMAC-SHA256\n{now}\n{scope}\n{}",
            hex(&Sha256::digest(request))
        );
        let mut key = hmac(format!("AWS4{}", self.secret).as_bytes(), day);
        for part in [region, service, "aws4_request"] {
            key = hmac(&key, part);
        }
        let signature = hex(&hmac(&key, &text));
        headers.retain(|(name, _)| name.starts_with("x-amz"));
        headers.push((
            "authorization".to_string(),
            format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={signature}",
                self.id
            ),
        ));
        Ok(headers)
    }
}

fn hmac(key: &[u8], text: &str) -> Vec<u8> {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&key, text.as_bytes()).as_ref().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The expected value comes from botocore, Amazon's own signer.
    #[test]
    fn signs_as_amazon_does() {
        let keys = AwsKeys {
            id: "AKID".into(),
            secret: "SECRET".into(),
            session: Some("TOKEN".into()),
        };
        let url = "https://bedrock-runtime.us-east-1.amazonaws.com/model/us.anthropic.claude-x-v1%3A0/converse-stream";
        let headers = keys
            .sign(url, br#"{"a":1}"#, "us-east-1", "bedrock", "20260102T030405Z")
            .unwrap();
        let (_, signed) = headers.last().unwrap();
        let expected = "2b2470c6509e6f2cc38403eeb3d7158bf6dc9218402b0f333360ef9f974bf333";
        assert!(signed.ends_with(expected), "{signed}");
    }

    #[test]
    fn reads_the_right_aws_profile() {
        let text = "[default]\naws_access_key_id = A\naws_secret_access_key=B\n\n\
                    [work]\naws_access_key_id = C\naws_secret_access_key = D\naws_session_token = E\n";
        let work = AwsKeys::from_profile(text, "work").unwrap();
        assert_eq!((work.id.as_str(), work.secret.as_str()), ("C", "D"));
        assert_eq!(work.session.as_deref(), Some("E"));
        assert!(AwsKeys::from_profile(text, "home").is_none());
    }
}
