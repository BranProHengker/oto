use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::code::CodeDialect;
use crate::credentials;

const FOLDER: &str = "ai";
const REQUEST_WAIT: Duration = Duration::from_secs(30);

/// Built-in provider templates speaking the OpenAI Chat Completions wire shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AiPreset {
    #[default]
    Gemini,
    Groq,
    OpenRouter,
    OpenAi,
    Ollama,
    Custom,
}

impl AiPreset {
    pub const ALL: [Self; 6] = [
        Self::Gemini,
        Self::Groq,
        Self::OpenRouter,
        Self::OpenAi,
        Self::Ollama,
        Self::Custom,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::Groq => "groq",
            Self::OpenRouter => "openrouter",
            Self::OpenAi => "openai",
            Self::Ollama => "ollama",
            Self::Custom => "custom",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Gemini => "settings-code-ai-preset-gemini",
            Self::Groq => "settings-code-ai-preset-groq",
            Self::OpenRouter => "settings-code-ai-preset-openrouter",
            Self::OpenAi => "settings-code-ai-preset-openai",
            Self::Ollama => "settings-code-ai-preset-ollama",
            Self::Custom => "settings-code-ai-preset-custom",
        }
    }

    pub fn default_url(self) -> &'static str {
        match self {
            Self::Gemini => "https://generativelanguage.googleapis.com/v1beta/openai",
            Self::Groq => "https://api.groq.com/openai/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::OpenAi => "https://api.openai.com/v1",
            Self::Ollama => "http://localhost:11434/v1",
            Self::Custom => "",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Gemini => "gemini-2.5-flash",
            Self::Groq => "llama-3.3-70b-versatile",
            Self::OpenRouter => "google/gemini-2.5-flash",
            Self::OpenAi => "gpt-4o-mini",
            Self::Ollama => "qwen2.5:3b",
            Self::Custom => "",
        }
    }

    pub fn needs_key(self) -> bool {
        !matches!(self, Self::Ollama)
    }
}

/// User-supplied AI configuration stored privately outside `settings.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    pub preset: AiPreset,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            preset: AiPreset::Gemini,
            base_url: AiPreset::Gemini.default_url().to_owned(),
            api_key: String::new(),
            model: AiPreset::Gemini.default_model().to_owned(),
        }
    }
}

impl AiConfig {
    pub fn is_configured(&self) -> bool {
        !self.base_url.trim().is_empty()
            && !self.model.trim().is_empty()
            && (!self.preset.needs_key() || !self.api_key.trim().is_empty())
    }
}

/// Returned when the upstream LLM provider rejects calls due to quota or rate limits (HTTP 429).
#[derive(Debug)]
pub struct RateLimited;

impl RateLimited {
    pub fn in_error(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Self>().is_some()
    }
}

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the ai provider rate-limited this request")
    }
}

impl std::error::Error for RateLimited {}

pub fn load() -> AiConfig {
    let path = file();
    let body = match std::fs::read(&path) {
        Ok(body) => body,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return AiConfig::default(),
        Err(error) => {
            log::warn!("code-ai: cannot read {}: {error}", path.display());
            return AiConfig::default();
        }
    };
    serde_json::from_slice(&body).unwrap_or_else(|error| {
        log::warn!("code-ai: cannot parse {}: {error}", path.display());
        AiConfig::default()
    })
}

pub fn store(config: &AiConfig) -> Result<()> {
    let body = serde_json::to_vec(config).context("cannot encode ai settings")?;
    credentials::write(&file(), &body).context("cannot store ai settings")
}

pub fn forget() {
    credentials::remove(&file());
}

fn file() -> std::path::PathBuf {
    credentials::dir(FOLDER).join(credentials::FILE)
}

fn http() -> &'static reqwest::Client {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(REQUEST_WAIT)
            .build()
            .unwrap_or_default()
    })
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: [Message<'a>; 2],
    temperature: f32,
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: ChoiceMessage,
}

#[derive(Deserialize)]
struct ChoiceMessage {
    content: Option<String>,
}

#[derive(Deserialize)]
struct LinesEnvelope {
    lines: Vec<String>,
}

/// Rewrites `lines` 1:1 into expressive TypeScript or Rust code via an OpenAI-compatible API.
pub async fn rewrite(
    config: &AiConfig,
    title: &str,
    artist: &str,
    lines: &[&str],
    backing: &[bool],
    dialect: CodeDialect,
) -> Result<Vec<String>> {
    if !config.is_configured() {
        bail!("ai rewriter is not configured");
    }
    if lines.is_empty() {
        return Ok(Vec::new());
    }

    let numbered: Vec<Value> = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            serde_json::json!({
                "i": index,
                "backing": backing.get(index).copied().unwrap_or(false),
                "text": *line,
            })
        })
        .collect();
    let payload = serde_json::to_string(&numbered).context("cannot encode lyrics input")?;
    let lang = match dialect {
        CodeDialect::TypeScript => "TypeScript (.ts)",
        CodeDialect::Rust => "Rust (.rs)",
    };

    let system = format!(
        "You are a poetic {lang} code formatter for a music player.\n\
         Rewrite each input lyric line into a clean, evocative single-line {lang} expression.\n\
         Rules:\n\
         1. Return STRICT JSON object: {{\"lines\": [\"...\", ...]}} with EXACTLY {count} strings in the exact input order.\n\
         2. Keep every sung word legible left-to-right inside identifiers, dot chains, or string literals.\n\
         3. Never duplicate sung lyric words in a dummy variable before '=' (avoid `let word = ...word(...)`). Prefer direct calls (`i.miss(you)`) or neutral handles.\n\
         4. If `backing` is true or the line is parenthesized background vocals, format it as a `// comment`.\n\
         5. Preserve empty lines as `\"\"`.\n\
         6. Keep each line concise (under 68 characters) and output ONLY raw JSON with no markdown fences.",
        count = lines.len(),
    );
    let user = format!("Track: {artist} - {title}\nInput lines:\n{payload}");

    let raw = complete(config, &system, &user).await?;
    let parsed = extract_lines(&raw).context("ai response did not contain a valid lines array")?;
    if parsed.len() != lines.len() {
        bail!(
            "ai returned {} lines instead of {}",
            parsed.len(),
            lines.len()
        );
    }
    Ok(parsed)
}

/// Validates connectivity, endpoint URL, model name, and credentials with a minimal prompt.
pub async fn test_connection(config: &AiConfig) -> Result<()> {
    if !config.is_configured() {
        bail!("fill in base URL, model, and API key first");
    }
    let reply = complete(config, "Reply only with JSON: {\"lines\":[\"ok\"]}", "ping").await?;
    if extract_lines(&reply).is_none() {
        bail!("unexpected response payload");
    }
    Ok(())
}

async fn complete(config: &AiConfig, system: &str, user: &str) -> Result<String> {
    let base = config.base_url.trim().trim_end_matches('/');
    let url = format!("{base}/chat/completions");
    let mut request = http().post(&url).json(&ChatRequest {
        model: config.model.trim(),
        messages: [
            Message {
                role: "system",
                content: system,
            },
            Message {
                role: "user",
                content: user,
            },
        ],
        temperature: 0.4,
    });
    let key = config.api_key.trim();
    if !key.is_empty() {
        request = request.bearer_auth(key);
    }

    let response = request.send().await.context("cannot reach ai endpoint")?;
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(RateLimited.into());
    }
    if !status.is_success() {
        let detail = response.text().await.unwrap_or_default();
        let brief: String = detail.chars().take(160).collect();
        bail!("endpoint returned {status}: {brief}");
    }
    let body: ChatResponse = response
        .json()
        .await
        .context("cannot decode chat completion json")?;
    body.choices
        .into_iter()
        .next()
        .and_then(|choice| choice.message.content)
        .context("ai response held no message text")
}

fn extract_lines(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    if let Ok(env) = serde_json::from_str::<LinesEnvelope>(trimmed) {
        return Some(env.lines);
    }
    if let Ok(arr) = serde_json::from_str::<Vec<String>>(trimmed) {
        return Some(arr);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    serde_json::from_str::<LinesEnvelope>(&trimmed[start..=end])
        .ok()
        .map(|env| env.lines)
}
