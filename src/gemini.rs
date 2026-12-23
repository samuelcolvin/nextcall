//! Minimal Gemini client: one blocking call that returns JSON matching a schema.
//!
//! Works with an API key (Google AI) or with Vertex, which takes the same request
//! body at another address and signs in with the user's `gcloud` login.

use anyhow::{Context, Result as AnyhowResult, bail};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::config::{self, GeminiConfig};

/// A configured model and how to sign in to it.
#[derive(Clone)]
pub struct Gemini {
    model: String,
    auth: Auth,
}

/// How requests are signed.
#[derive(Clone)]
enum Auth {
    Key(String),
    Vertex { project: String, location: String },
}

impl Gemini {
    /// `None` without a Vertex project or an API key. That isn't an error: calls
    /// are still transcribed and pushed, just without a summary.
    pub fn from_config(config: &GeminiConfig) -> Option<Self> {
        let auth = match &config.vertex_project {
            Some(project) => Auth::Vertex {
                project: project.clone(),
                location: config.vertex_location.clone(),
            },
            None => Auth::Key(
                config
                    .api_key
                    .clone()
                    .filter(|key| !key.is_empty())
                    .or_else(|| env::var("GEMINI_API_KEY").ok())
                    .filter(|key| !key.is_empty())?,
            ),
        };
        Some(Self {
            model: config.model.clone(),
            auth,
        })
    }

    /// The same, with the model configured for shortening titles.
    pub fn for_titles(config: &GeminiConfig) -> Option<Self> {
        let gemini = Self::from_config(config)?;
        Some(Self {
            model: config.title_model.clone(),
            ..gemini
        })
    }

    /// The model name, recorded in each transcript's frontmatter.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Asks the model for JSON matching `schema` and parses it as `T`.
    /// `thinking` is a level such as "low" or "medium". Blocks for up to 5 minutes.
    pub fn generate<T: DeserializeOwned>(
        &self,
        system: &str,
        prompt: &str,
        schema: &Value,
        thinking: &str,
    ) -> AnyhowResult<T> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(300))
            .build()?;
        let request = client.post(self.url());
        let request = match &self.auth {
            Auth::Key(key) => request.header("x-goog-api-key", key),
            Auth::Vertex { project, .. } => {
                let (token, quota_project) = google_token(&client)?;
                request
                    .bearer_auth(token)
                    .header("x-goog-user-project", quota_project.as_ref().unwrap_or(project))
            }
        };
        let response = request
            .json(&body(system, prompt, schema, thinking))
            .send()
            .context("calling Gemini")?;
        let status = response.status();
        let text = response.text().context("reading Gemini's reply")?;
        if !status.is_success() {
            bail!("Gemini returned {status}: {}", error_message(&text));
        }
        parse_reply(&text)
    }

    fn url(&self) -> String {
        let model = &self.model;
        match &self.auth {
            Auth::Key(_) => {
                format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent")
            }
            Auth::Vertex { project, location } => {
                // the global endpoint has no region prefix
                let host = match location.as_str() {
                    "global" => "aiplatform.googleapis.com".to_owned(),
                    region => format!("{region}-aiplatform.googleapis.com"),
                };
                format!(
                    "https://{host}/v1/projects/{project}/locations/{location}/publishers/google/models/{model}:generateContent"
                )
            }
        }
    }
}

/// An answer Gemini charged for that asking again wouldn't improve: cut short,
/// blocked, or not matching the schema. Callers should not retry.
#[derive(Debug)]
pub struct Rejected(String);

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Rejected {}

/// The request body, identical for both endpoints.
fn body(system: &str, prompt: &str, schema: &Value, thinking: &str) -> Value {
    json!({
        "systemInstruction": {"parts": [{"text": system}]},
        "contents": [{"role": "user", "parts": [{"text": prompt}]}],
        "generationConfig": {
            "responseMimeType": "application/json",
            "responseJsonSchema": schema,
            "thinkingConfig": {"thinkingLevel": thinking},
        },
    })
}

/// The human-readable part of an API error, or the start of whatever came back.
fn error_message(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| Some(v.pointer("/error/message")?.as_str()?.to_owned()))
        .unwrap_or_else(|| text.chars().take(200).collect())
}

/// Extracts and parses the JSON the model wrote, skipping any thinking parts.
fn parse_reply<T: DeserializeOwned>(text: &str) -> AnyhowResult<T> {
    let reply: Value = serde_json::from_str(text).context("Gemini's reply isn't JSON")?;
    let candidate = reply
        .pointer("/candidates/0")
        .ok_or_else(|| Rejected(format!("Gemini returned no answer: {}", reply["promptFeedback"])))?;
    let finish = candidate["finishReason"].as_str().unwrap_or("STOP");
    // e.g. MAX_TOKENS or SAFETY: the JSON would be cut short or missing
    if finish != "STOP" {
        return Err(Rejected(format!("Gemini stopped early: {finish}")).into());
    }
    let json: String = candidate
        .pointer("/content/parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|part| part["thought"] != true)
        .filter_map(|part| part["text"].as_str())
        .collect();
    serde_json::from_str(&json)
        .map_err(|err| Rejected(format!("Gemini's answer doesn't match the schema: {err}")).into())
}

/// The login `gcloud auth application-default login` saves.
#[derive(Deserialize)]
struct GcloudLogin {
    #[serde(rename = "type")]
    kind: String,
    client_id: Option<String>,
    client_secret: Option<String>,
    refresh_token: Option<String>,
    quota_project_id: Option<String>,
}

/// The current access token and when to stop using it.
static TOKEN: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// An access token from the user's `gcloud` login, with the project it bills to
/// if the login names one. Tokens last an hour and are reused until 5 minutes
/// before that. Only user logins work, not service account files.
fn google_token(client: &Client) -> AnyhowResult<(String, Option<String>)> {
    const HINT: &str = "run `gcloud auth application-default login`";

    #[derive(Deserialize)]
    struct Token {
        access_token: String,
        expires_in: u64,
    }

    let path = match env::var_os("GOOGLE_APPLICATION_CREDENTIALS") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(config::home()?).join(".config/gcloud/application_default_credentials.json"),
    };
    let login = fs::read_to_string(&path).with_context(|| format!("no Google login at {}: {HINT}", path.display()))?;
    let login: GcloudLogin = serde_json::from_str(&login).context("reading the Google login")?;
    if login.kind != "authorized_user" {
        bail!("unsupported Google login type {:?}: {HINT}", login.kind);
    }

    let mut cached = TOKEN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((token, expires)) = &*cached
        && Instant::now() < *expires
    {
        return Ok((token.clone(), login.quota_project_id));
    }
    let response = client
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", login.client_id.as_deref().unwrap_or_default()),
            ("client_secret", login.client_secret.as_deref().unwrap_or_default()),
            ("refresh_token", login.refresh_token.as_deref().unwrap_or_default()),
        ])
        .send()
        .context("refreshing the Google login")?;
    if !response.status().is_success() {
        bail!("the Google login has expired ({}): {HINT}", response.status());
    }
    let token: Token = response.json().context("refreshing the Google login")?;
    let lifetime = Duration::from_secs(token.expires_in.saturating_sub(300));
    *cached = Some((token.access_token.clone(), Instant::now() + lifetime));
    Ok((token.access_token, login.quota_project_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(toml: &str) -> GeminiConfig {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn urls() {
        let key = Gemini::from_config(&config("api_key = 'k'")).unwrap();
        assert_eq!(
            key.url(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-argon:generateContent"
        );
        let vertex = Gemini::from_config(&config("vertex_project = 'p'")).unwrap();
        assert_eq!(
            vertex.url(),
            "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/google/models/gemini-4-argon:generateContent"
        );
        let regional = Gemini::from_config(&config("vertex_project = 'p'\nvertex_location = 'europe-west4'")).unwrap();
        assert!(
            regional
                .url()
                .starts_with("https://europe-west4-aiplatform.googleapis.com/")
        );
    }

    #[test]
    fn replies() {
        #[derive(Deserialize)]
        struct Out {
            a: i32,
        }
        let ok = r#"{"candidates":[{"finishReason":"STOP","content":{"parts":[
            {"thought":true,"text":"hmm"},{"text":"{\"a\":"},{"text":"1}"}]}}]}"#;
        assert_eq!(parse_reply::<Out>(ok).unwrap().a, 1);
        let cut = r#"{"candidates":[{"finishReason":"MAX_TOKENS","content":{"parts":[{"text":"{"}]}}]}"#;
        let cut = parse_reply::<Out>(cut).err().unwrap();
        assert!(cut.to_string().contains("MAX_TOKENS"));
        // billed and no better next time, so marked as not worth retrying
        assert!(cut.context("summarising").downcast_ref::<Rejected>().is_some());
        let blocked = parse_reply::<Out>(r#"{"promptFeedback":{"blockReason":"OTHER"}}"#)
            .err()
            .unwrap();
        assert!(blocked.downcast_ref::<Rejected>().is_some());
        let wrong = r#"{"candidates":[{"finishReason":"STOP","content":{"parts":[{"text":"{}"}]}}]}"#;
        assert!(
            parse_reply::<Out>(wrong)
                .err()
                .unwrap()
                .downcast_ref::<Rejected>()
                .is_some()
        );
        // not an answer at all, such as a proxy's error page: worth another try
        assert!(
            parse_reply::<Out>("<html>")
                .err()
                .unwrap()
                .downcast_ref::<Rejected>()
                .is_none()
        );
        assert_eq!(error_message(r#"{"error":{"message":"bad key"}}"#), "bad key");
        assert_eq!(error_message("<html>"), "<html>");
    }
}
