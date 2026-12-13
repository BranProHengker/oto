use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::code::CodeDialect;
use crate::credentials;

const FOLDER: &str = "ai";
const REQUEST_WAIT: Duration = Duration::from_secs(75);
/// Chunk long songs so output stays comfortably within completion limits without triggering burst 429s.
const BATCH_LINES: usize = 36;
const MAX_ATTEMPTS: usize = 3;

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
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat<'a>>,
}

#[derive(Serialize)]
struct ResponseFormat<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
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

#[derive(Deserialize)]
struct ItemsEnvelope {
    items: Vec<IndexedItem>,
}

#[derive(Deserialize)]
struct IndexedItem {
    i: usize,
    code: String,
}

/// Rewritten lines plus whether every chunk came from the AI without partial fallback.
pub struct AiRewrite {
    pub lines: Vec<String>,
    pub complete: bool,
}

/// Rewrites `lines` 1:1 into expressive TypeScript or Rust code via an OpenAI-compatible API.
pub async fn rewrite(
    config: &AiConfig,
    title: &str,
    artist: &str,
    lines: &[&str],
    backing: &[bool],
    dialect: CodeDialect,
) -> Result<AiRewrite> {
    if !config.is_configured() {
        bail!("ai rewriter is not configured");
    }
    if lines.is_empty() {
        return Ok(AiRewrite {
            lines: Vec::new(),
            complete: true,
        });
    }
    if lines.len() <= BATCH_LINES {
        return Ok(AiRewrite {
            lines: rewrite_chunk(config, title, artist, lines, backing, dialect).await?,
            complete: true,
        });
    }

    let chunks: Vec<(&[&str], &[bool])> = (0..lines.len())
        .step_by(BATCH_LINES)
        .map(|start| {
            let end = (start + BATCH_LINES).min(lines.len());
            (&lines[start..end], backing.get(start..end).unwrap_or(&[]))
        })
        .collect();

    let mut out = Vec::with_capacity(lines.len());
    let mut any_ok = false;
    let mut all_ok = true;
    let mut first_err: Option<anyhow::Error> = None;

    for (index, (chunk_lines, chunk_backing)) in chunks.into_iter().enumerate() {
        if index > 0 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        match rewrite_chunk(config, title, artist, chunk_lines, chunk_backing, dialect).await {
            Ok(part) => {
                any_ok = true;
                out.extend(part);
            }
            Err(error) => {
                if RateLimited::in_error(&error) {
                    return Err(error);
                }
                log::warn!("code-ai: chunk fallback to heuristic: {error:#}");
                all_ok = false;
                if first_err.is_none() {
                    first_err = Some(error);
                }
                let fallback = super::code::rewrite_heuristic(chunk_lines, chunk_backing, dialect);
                out.extend(fallback.lines.into_iter().map(|line| line.text));
            }
        }
    }

    if !any_ok && let Some(error) = first_err {
        return Err(error);
    }
    Ok(AiRewrite {
        lines: out,
        complete: all_ok,
    })
}

async fn rewrite_chunk(
    config: &AiConfig,
    title: &str,
    artist: &str,
    lines: &[&str],
    backing: &[bool],
    dialect: CodeDialect,
) -> Result<Vec<String>> {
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
    let (lang, examples) = match dialect {
        CodeDialect::TypeScript => (
            "TypeScript (.ts)",
            "Example input -> output:\n\
             \"It's somewhere I go\" -> \"itsSomewhere(iGo);\"\n\
             \"When I need to remember your face\" -> \"when(iNeedToRemember(yourFace));\"\n\
             \"I wanna get it right this time\" -> \"await wanna.getItRight(thisTime);\"\n\
             \"Cos you're on my mind\" -> \"cos(youreOnMyMind);\"\n\
             \"We get married in our head\" -> \"we.getMarried({ in: ourHead });\"\n\
             \"Something to do while we try to recall how we met\" -> \"somethingToDo(() => we.tryToRecall(howWeMet));\"\n\
             \"Do you think I have forgotten about you?\" -> \"doYou.think(i.haveForgotten(\\\"about you\\\"))?;\"\n\
             \"Wait and pretend\" -> \"await waitAndPretend();\"\n\
             \"(So don't let go)\" -> \"// so don't let go\"\n\
             \"Kamu buat aku jadi pusing meleleh\" -> \"await kamu.buatAku(jadiPusingMeleleh);\"\n\
             \"Yang lain engga boleh\" -> \"if (yangLain) enggaBoleh();\"",
        ),
        CodeDialect::Rust => (
            "Rust (.rs)",
            "Example input -> output:\n\
             \"It's somewhere I go\" -> \"its_somewhere(i_go);\"\n\
             \"When I need to remember your face\" -> \"when(i_need_to_remember(your_face));\"\n\
             \"I wanna get it right this time\" -> \"wanna::get_it_right(this_time).await;\"\n\
             \"Cos you're on my mind\" -> \"cos(youre_on_my_mind);\"\n\
             \"We get married in our head\" -> \"we.get_married(In::OurHead);\"\n\
             \"Something to do while we try to recall how we met\" -> \"something_to_do(|| we.try_to_recall(how_we_met));\"\n\
             \"Do you think I have forgotten about you?\" -> \"do_you.think(i.have_forgotten(\\\"about you\\\"))?;\"\n\
             \"Wait and pretend\" -> \"wait_and_pretend().await;\"\n\
             \"(So don't let go)\" -> \"// so don't let go\"\n\
             \"Kamu buat aku jadi pusing meleleh\" -> \"kamu.buat_aku(jadi_pusing_meleleh).await;\"\n\
             \"Yang lain engga boleh\" -> \"if yang_lain { engga_boleh(); }\"",
        ),
    };

    let system = format!(
        "You are a poetic {lang} code formatter for a music player.\n\
         Rewrite each input lyric line (`i` from 0 to {last}) into ONE expressive, idiomatic {lang} statement in the exact lyric language.\n\
         Rules:\n\
         1. Return STRICT JSON object: {{\"items\": [{{\"i\": 0, \"code\": \"...\"}}, ...]}} with ONE entry per input index `i` (0..{last}).\n\
         2. PRESERVE EVERY SUNG WORD: keep ALL sung words readable left-to-right in order. NEVER drop, shorten, or replace sung words (`I have forgotten` stays `i.haveForgotten`, NOT `forgot`).\n\
         3. NO WORD-BY-WORD CALLS OR DOT-SPAMMING: NEVER put `()` or `.` after every single word (`i().wanna().get().it()`, `wait.and.pretend`), and NEVER split phrases into comma-separated single words (`konnichi(wa, machi, e)`). Group natural phrases into cohesive identifiers (`wanna.getItRight(thisTime)`, `youreOnMyMind`) and fold contractions cleanly (`im`, `ive`, `youre`, `its`, NEVER `iM`, `iVe`, `youRe`, `itS`).\n\
         4. NO SYNTHETIC TYPES OR EXTRA WORDS: NEVER invent TypeScript/Rust types (`<boolean>`, `<string>`, `<void>`, `<any>`, `Promise`, `: bool`) or dummy variables (`const x = ...`) that were not sung in the line.\n\
         5. NO STRING WRAPPERS: never wrap entire lines in `say(\"...\")`, `play(\"...\")`, `sing(\"...\")`, `lyric(\"...\")`, `console.log(\"...\")`, or raw backticks. Short string quotes are only for iconic emphasis (`\"about you\"`).\n\
         6. If `backing` is true or the line is parenthesized background vocals, format it as a `// comment`.\n\
         7. Preserve trailing `?` on question lines (`)?;` at the end of the statement, e.g. `doYou.think(i.haveForgotten())?;`). Preserve empty lines as `\"\"`. Output ONLY raw JSON with no markdown fences.\n\
         {examples}",
        last = lines.len().saturating_sub(1),
    );
    let user = format!("Track: {artist} - {title}\nInput lines:\n{payload}");

    let raw = complete(config, &system, &user).await?;
    align_response(&raw, lines, backing, dialect).with_context(|| {
        let preview: String = raw.chars().take(200).collect();
        format!("ai response did not contain usable code lines: {preview}")
    })
}

/// Validates connectivity, endpoint URL, model name, and credentials with a minimal prompt.
pub async fn test_connection(config: &AiConfig) -> Result<()> {
    if !config.is_configured() {
        bail!("fill in base URL, model, and API key first");
    }
    let reply = complete(
        config,
        "Reply only with JSON: {\"items\":[{\"i\":0,\"code\":\"ok()\"}]}",
        "ping",
    )
    .await?;
    if !has_valid_payload(&reply) {
        bail!("unexpected response payload");
    }
    Ok(())
}

async fn complete(config: &AiConfig, system: &str, user: &str) -> Result<String> {
    let base = config.base_url.trim().trim_end_matches('/');
    let url = format!("{base}/chat/completions");
    let key = config.api_key.trim();
    let skip_thinking = base.contains("generativelanguage.googleapis.com");
    let send = |json_mode: bool, minimal_reasoning: bool| {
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
            max_tokens: 8192,
            reasoning_effort: minimal_reasoning.then_some("none"),
            response_format: json_mode.then_some(ResponseFormat {
                kind: "json_object",
            }),
        });
        if !key.is_empty() {
            request = request.bearer_auth(key);
        }
        request.send()
    };

    for attempt in 0..MAX_ATTEMPTS {
        let mut response = match send(true, skip_thinking).await {
            Ok(resp) => resp,
            Err(error) => {
                if attempt + 1 < MAX_ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(1200 * (attempt as u64 + 1))).await;
                    continue;
                }
                return Err(error).context("cannot reach ai endpoint");
            }
        };
        if matches!(
            response.status(),
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        ) {
            response = send(false, false)
                .await
                .context("cannot reach ai endpoint")?;
        }
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS
            || matches!(
                status,
                StatusCode::INTERNAL_SERVER_ERROR
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            )
        {
            if attempt + 1 < MAX_ATTEMPTS {
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map(|secs| Duration::from_secs(secs.clamp(1, 8)))
                    .unwrap_or_else(|| Duration::from_millis(1200 * (attempt as u64 + 1)));
                tokio::time::sleep(retry_after).await;
                continue;
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                return Err(RateLimited.into());
            }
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
        return body
            .choices
            .into_iter()
            .next()
            .and_then(|choice| choice.message.content)
            .context("ai response held no message text");
    }

    bail!("ai request exhausted retries")
}

fn strip_fences(raw: &str) -> String {
    let without_think = if let Some(after) = raw.rsplit("</think>").next()
        && raw.contains("<think>")
    {
        after
    } else {
        raw
    };
    let trimmed = without_think.trim();
    let unfenced = if let Some(start) = trimmed.find("```") {
        let after_tick = &trimmed[start + 3..];
        let body = after_tick
            .strip_prefix("json")
            .unwrap_or(after_tick)
            .trim_start_matches(['\r', '\n']);
        body.split("```").next().unwrap_or(body)
    } else {
        trimmed
    };
    unfenced.trim().to_owned()
}

fn slice_object(trimmed: &str) -> Option<&str> {
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (end >= start).then_some(&trimmed[start..=end])
}

fn has_valid_payload(raw: &str) -> bool {
    let cleaned = strip_fences(raw);
    let trimmed = cleaned.as_str();
    let obj = slice_object(trimmed);
    serde_json::from_str::<ItemsEnvelope>(trimmed).is_ok()
        || obj.is_some_and(|s| serde_json::from_str::<ItemsEnvelope>(s).is_ok())
        || serde_json::from_str::<LinesEnvelope>(trimmed).is_ok()
        || obj.is_some_and(|s| serde_json::from_str::<LinesEnvelope>(s).is_ok())
        || serde_json::from_str::<Vec<String>>(trimmed).is_ok()
}

fn recover_partial_items(trimmed: &str, len: usize) -> Vec<Option<String>> {
    let mut slots: Vec<Option<String>> = vec![None; len];
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let mut depth = 0usize;
            let mut in_str = false;
            let mut escape = false;
            let mut j = i;
            let mut found_end = None;
            while j < bytes.len() {
                let b = bytes[j];
                if in_str {
                    if escape {
                        escape = false;
                    } else if b == b'\\' {
                        escape = true;
                    } else if b == b'"' {
                        in_str = false;
                    }
                } else if b == b'"' {
                    in_str = true;
                } else if b == b'{' {
                    depth += 1;
                } else if b == b'}' {
                    depth -= 1;
                    if depth == 0 {
                        found_end = Some(j);
                        break;
                    }
                }
                j += 1;
            }
            if let Some(end) = found_end
                && let Ok(item) = serde_json::from_str::<IndexedItem>(&trimmed[i..=end])
                && let Some(slot) = slots.get_mut(item.i)
                && slot.is_none()
            {
                *slot = Some(item.code);
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    slots
}

fn align_response(
    raw: &str,
    lines: &[&str],
    backing: &[bool],
    dialect: CodeDialect,
) -> Option<Vec<String>> {
    let cleaned = strip_fences(raw);
    let trimmed = cleaned.as_str();
    let fallback = |index: usize| {
        super::code::format_line_varied(
            lines[index],
            backing.get(index).copied().unwrap_or(false),
            dialect,
            index,
        )
    };

    if let Some(items) = serde_json::from_str::<ItemsEnvelope>(trimmed)
        .ok()
        .or_else(|| {
            slice_object(trimmed).and_then(|s| serde_json::from_str::<ItemsEnvelope>(s).ok())
        })
    {
        let mut slots: Vec<Option<String>> = vec![None; lines.len()];
        let mut matched = 0usize;
        for item in items.items {
            if let Some(slot) = slots.get_mut(item.i)
                && slot.is_none()
            {
                *slot = Some(item.code);
                matched += 1;
            }
        }
        if matched > 0 {
            return Some(
                slots
                    .into_iter()
                    .enumerate()
                    .map(|(index, entry)| match entry {
                        Some(code) if lines[index].trim().is_empty() || !code.trim().is_empty() => {
                            code
                        }
                        _ => fallback(index),
                    })
                    .collect(),
            );
        }
    }

    let rescued = recover_partial_items(trimmed, lines.len());
    if rescued.iter().any(Option::is_some) {
        return Some(
            rescued
                .into_iter()
                .enumerate()
                .map(|(index, entry)| match entry {
                    Some(code) if lines[index].trim().is_empty() || !code.trim().is_empty() => code,
                    _ => fallback(index),
                })
                .collect(),
        );
    }

    let mut arr = serde_json::from_str::<LinesEnvelope>(trimmed)
        .ok()
        .map(|env| env.lines)
        .or_else(|| serde_json::from_str::<Vec<String>>(trimmed).ok())
        .or_else(|| {
            slice_object(trimmed)
                .and_then(|s| serde_json::from_str::<LinesEnvelope>(s).ok())
                .map(|env| env.lines)
        })?;

    if arr.len() > lines.len() && arr.len().saturating_sub(lines.len()) <= 6 {
        // Drop surplus blank lines emitted between stanzas when the source didn't have them.
        let non_empty: Vec<String> = arr
            .iter()
            .filter(|l| !l.trim().is_empty())
            .cloned()
            .collect();
        let src_non_empty = lines.iter().filter(|l| !l.trim().is_empty()).count();
        if non_empty.len() == src_non_empty {
            let mut iter = non_empty.into_iter();
            return Some(
                lines
                    .iter()
                    .map(|src| {
                        if src.trim().is_empty() {
                            String::new()
                        } else {
                            iter.next().unwrap_or_default()
                        }
                    })
                    .collect(),
            );
        }
        arr.truncate(lines.len());
    }

    if arr.len().abs_diff(lines.len()) <= 4 {
        let mut aligned = Vec::with_capacity(lines.len());
        for (index, line) in lines.iter().enumerate() {
            match arr.get(index) {
                Some(code) if line.trim().is_empty() || !code.trim().is_empty() => {
                    aligned.push(code.clone())
                }
                _ => aligned.push(fallback(index)),
            }
        }
        return Some(aligned);
    }

    None
}
