use anyhow::{bail, Context, Result};
use reqwest::Client;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::info;

use omni_core::config::{LlmAuth, LlmConfig};

/// How a request is written (P23.1), decided once from the endpoint's host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wire {
    /// OpenAI chat completions: everybody but Anthropic.
    Chat,
    /// Anthropic's Messages API. Its OpenAI-compatible address refuses the
    /// fields the chat wire sends and has no prompt cache.
    /// Written with reqwest: Anthropic's own Rust SDK needs a C toolchain (rustls), which this project excludes.
    Messages,
}

/// The one host the Messages API is spoken to.
const ANTHROPIC_HOST: &str = "api.anthropic.com";
const ANTHROPIC_MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// The least `max_tokens` sent to the Messages API: thinking counts toward it.
/// A ceiling, not a cost.
const MESSAGES_MIN_TOKENS: u32 = 2048;
/// The `output_config.effort` values the Messages API knows.
const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

impl Wire {
    fn of(endpoint: &str) -> Self {
        let host = reqwest::Url::parse(endpoint.trim()).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase));
        if host.as_deref() == Some(ANTHROPIC_HOST) {
            Self::Messages
        } else {
            Self::Chat
        }
    }
}

/// One chat endpoint, local or online (plan P4.22).
///
/// Nearly every runtime and provider speaks OpenAI's chat completions: LM
/// Studio, Ollama, GenieX, llama.cpp and vLLM locally; OpenAI, Azure OpenAI
/// (v1 API), Google Gemini, OpenRouter, Mistral and Groq online. Anthropic is
/// asked through its own Messages API ([`Wire`], P23.1). What
/// differs is how the key is sent (`LlmAuth`) and which optional request
/// fields a server accepts. The client sends the most useful form first and,
/// when a server answers 400/422, drops the field it objects to and
/// remembers that, so one configuration works everywhere.
pub struct LlmClient {
    client: Client,
    wire: Wire,
    /// Mail content sent here leaves the station.
    online: bool,
    /// `…/chat/completions`, or `…/v1/messages` on the Messages wire.
    endpoint: String,
    model: String,
    auth: LlmAuth,
    api_key: String,
    disable_thinking: bool,
    /// An explicit `reasoning_effort` (the repair rung: "medium"); sent instead
    /// of the "none" `disable_thinking` asks for.
    reasoning_effort: Option<String>,
    /// The server refused `response_format: json_schema`: use `json_object`.
    no_json_schema: AtomicBool,
    /// …and refused `json_object` too: no `response_format` at all (the
    /// prompt still asks for JSON, and the answer is validated either way).
    no_response_format: AtomicBool,
    /// Refused `reasoning_effort`.
    no_reasoning_param: AtomicBool,
    /// Refused `temperature` (some reasoning models accept only the default).
    no_temperature: AtomicBool,
    /// Wants `max_completion_tokens` instead of `max_tokens` (newer OpenAI).
    use_max_completion_tokens: AtomicBool,
    /// Messages wire: refused `output_config.effort` (an older model).
    no_effort: AtomicBool,
    /// Messages wire: refused `output_config.format`.
    no_output_format: AtomicBool,
    /// Messages wire: refused `cache_control`.
    no_cache_control: AtomicBool,
    /// Messages wire: refused the cache's `ttl`.
    no_cache_ttl: AtomicBool,
}

impl std::fmt::Debug for LlmClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the key: this can end up in a log line.
        f.debug_struct("LlmClient")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

/// The tokens one completion used, as the provider reports them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// On the Messages wire without the two cache counts below.
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    /// Prompt tokens read from the provider's prompt cache (Messages wire).
    pub cached_tokens: u32,
    /// Prompt tokens written to it.
    pub cache_write_tokens: u32,
}

/// A token count of an answer, 0 when it is not there.
fn token_count(data: &serde_json::Value, pointer: &str) -> u32 {
    data.pointer(pointer).and_then(|v| v.as_u64()).map_or(0, |n| n.min(u64::from(u32::MAX)) as u32)
}

/// Whether an error text names the request field `field` as a word of its own
/// («ttl», not «throttled»).
fn names_field(body: &str, field: &str) -> bool {
    body.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).any(|w| w.eq_ignore_ascii_case(field))
}

/// Strip a Markdown code fence some models wrap JSON in.
pub fn strip_json_fence(content: &str) -> &str {
    let s = content.trim();
    if let Some(rest) = s.strip_prefix("```json") {
        rest.trim_end_matches("```").trim()
    } else if let Some(rest) = s.strip_prefix("```") {
        rest.trim_end_matches("```").trim()
    } else {
        s
    }
}

/// The JSON object in a model's answer: the whole answer, the inside of a
/// code fence, or the outermost `{…}` when the model wrote a sentence first.
pub fn extract_json_object(content: &str) -> Result<serde_json::Value> {
    let fenced = strip_json_fence(content);
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(fenced) {
        if v.is_object() {
            return Ok(v);
        }
    }
    if let (Some(a), Some(b)) = (fenced.find('{'), fenced.rfind('}')) {
        if a < b {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&fenced[a..=b]) {
                if v.is_object() {
                    return Ok(v);
                }
            }
        }
    }
    // Never the answer itself: this error is logged (P18.30, HANDOFF §4.11).
    Err(anyhow::Error::new(MalformedAnswer)
        .context(format!("LLM answer is not a JSON object ({} characters)", content.chars().count())))
}

/// Marks an error as "the model answered, but not with a JSON object" (P18.30).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MalformedAnswer;

impl std::fmt::Display for MalformedAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the answer is not a JSON object")
    }
}

impl std::error::Error for MalformedAnswer {}

/// Marks an error as "the provider answered with this HTTP status" (P18.30).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpStatus(pub u16);

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.0)
    }
}

impl std::error::Error for HttpStatus {}

/// What a failed call was, as an assist journal code (P18.30): `timeout`,
/// `unreachable`, `malformed` or `http_error`.
pub fn failure_kind(e: &anyhow::Error) -> &'static str {
    for cause in e.chain() {
        if let Some(r) = cause.downcast_ref::<reqwest::Error>() {
            if r.is_timeout() {
                return "timeout";
            }
            if r.is_connect() {
                return "unreachable";
            }
            if r.is_decode() {
                return "malformed";
            }
        }
        if cause.downcast_ref::<MalformedAnswer>().is_some() {
            return "malformed";
        }
        if cause.downcast_ref::<HttpStatus>().is_some() {
            return "http_error";
        }
    }
    "http_error"
}

/// Whether a failed call says the provider itself is out for now: no
/// connection, no answer in time, a refused key (401, 403), a limit (429) or
/// its own error (5xx). An answer that is no use (a refusal, a spent budget,
/// no JSON) or a rejected request says nothing about the next mail.
pub fn provider_is_out(e: &anyhow::Error) -> bool {
    if let Some(s) = e.chain().find_map(|c| c.downcast_ref::<HttpStatus>()) {
        return matches!(s.0, 401 | 403 | 408 | 429 | 500..=599);
    }
    // A request that never got its answer is one, whatever broke it.
    failure_kind(e) != "malformed" && e.chain().any(|c| c.downcast_ref::<reqwest::Error>().is_some())
}

fn malformed(message: String) -> anyhow::Error {
    anyhow::Error::new(MalformedAnswer).context(message)
}

/// Whether `base_url` is on this machine or the station network. Anything
/// else is "online": mail content leaves the building, so the assist redacts
/// contact details first (plan P4.22).
pub fn is_local_endpoint(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => {
            let first = ip.segments()[0];
            ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
        Err(_) => {
            host == "localhost"
                || host.ends_with(".localhost")
                || host.ends_with(".local")
                || host.ends_with(".lan")
                || host.ends_with(".internal")
                || !host.contains('.')
        }
    }
}

/// A base URL the panel may save: http(s), and https for anything online
/// (the key and mail text would otherwise cross the internet in clear).
pub fn check_base_url(base_url: &str) -> std::result::Result<(), String> {
    let url = reqwest::Url::parse(base_url.trim()).map_err(|_| "The base URL is not a URL.".to_string())?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_local_endpoint(base_url) => Ok(()),
        "http" => Err("An online provider must use https://: the key and the mail text would cross the internet in clear.".into()),
        _ => Err("The base URL must start with http:// or https://.".into()),
    }
}

/// `…/v1` + `/chat/completions`, whatever form the operator typed.
fn chat_url(endpoint: &str) -> String {
    let clean = endpoint.trim().trim_end_matches('/');
    if clean.ends_with("/chat/completions") {
        clean.to_string()
    } else if clean.ends_with("/v1") || clean.contains("/openai") || clean.ends_with("/v1beta") {
        format!("{clean}/chat/completions")
    } else {
        format!("{clean}/v1/chat/completions")
    }
}

impl LlmClient {
    pub fn new(endpoint: &str, model: &str) -> Self {
        Self::with_timeout(endpoint, model, Duration::from_secs(240))
    }

    /// A keyless client whose every request gives up after `timeout`.
    pub fn with_timeout(endpoint: &str, model: &str, timeout: Duration) -> Self {
        let cfg = LlmConfig {
            timeout_secs: timeout.as_secs().max(1),
            disable_thinking: false,
            ..LlmConfig::default()
        };
        Self::from_settings(endpoint, model, &cfg)
    }

    /// A client for the configured provider: key, auth style, thinking.
    pub fn from_settings(endpoint: &str, model: &str, cfg: &LlmConfig) -> Self {
        let wire = Wire::of(endpoint);
        let builder = Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs.clamp(1, 600)))
            .connect_timeout(Duration::from_secs(10));
        // reqwest would carry `x-api-key` along to wherever a redirect points.
        let builder = if wire == Wire::Messages { builder.redirect(reqwest::redirect::Policy::none()) } else { builder };
        let client = builder.build().unwrap_or_default();
        let endpoint = match wire {
            Wire::Chat => chat_url(endpoint),
            // Whatever path the panel saved (`/v1`, `/v1/chat/completions`): the key goes nowhere else.
            Wire::Messages => ANTHROPIC_MESSAGES_URL.to_string(),
        };
        Self {
            client,
            wire,
            online: !is_local_endpoint(&endpoint),
            endpoint,
            model: model.trim().to_string(),
            auth: cfg.auth,
            api_key: cfg.api_key.trim().to_string(),
            disable_thinking: cfg.disable_thinking,
            reasoning_effort: None,
            no_json_schema: AtomicBool::new(false),
            no_response_format: AtomicBool::new(false),
            no_reasoning_param: AtomicBool::new(false),
            no_temperature: AtomicBool::new(false),
            use_max_completion_tokens: AtomicBool::new(false),
            no_effort: AtomicBool::new(false),
            no_output_format: AtomicBool::new(false),
            no_cache_control: AtomicBool::new(false),
            no_cache_ttl: AtomicBool::new(false),
        }
    }

    /// Speak the Messages API to the server this client already points at
    /// (tests: a fake server is never `api.anthropic.com`).
    #[doc(hidden)]
    pub fn with_messages_wire(mut self) -> Self {
        self.endpoint = self.endpoint.replace("/chat/completions", "/messages");
        self.wire = Wire::Messages;
        self
    }

    /// Treat this endpoint as online: redaction and the daily limit apply
    /// (tests: a fake server is always local). Never the other way round.
    #[doc(hidden)]
    pub fn treated_as_online(mut self) -> Self {
        self.online = true;
        self
    }

    /// Keywords are asked for and answered as lists of `{id, keyword}`: the
    /// Messages API's structured outputs allow no open map.
    pub(crate) fn wants_lists(&self) -> bool {
        self.wire == Wire::Messages
    }

    /// Send this `reasoning_effort` (when not blank) instead of the one
    /// `disable_thinking` implies. A server that refuses the field still gets
    /// the request again without it.
    pub fn with_reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort.map(|e| e.trim().to_string()).filter(|e| !e.is_empty());
        self
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Mail content sent here leaves the station.
    pub fn is_online(&self) -> bool {
        self.online
    }

    fn authed(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.wire == Wire::Messages {
            // Always `x-api-key`, whatever `auth` an older panel saved for the compatible address.
            let rb = rb.header("anthropic-version", ANTHROPIC_VERSION);
            return if self.api_key.is_empty() { rb } else { rb.header("x-api-key", &self.api_key) };
        }
        if self.api_key.is_empty() {
            return rb;
        }
        match self.auth {
            LlmAuth::None => rb,
            LlmAuth::Bearer => rb.bearer_auth(&self.api_key),
            LlmAuth::ApiKeyHeader => rb.header("api-key", &self.api_key),
        }
    }

    /// An HTTP failure in words an operator can act on. Never the key.
    fn explain(&self, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
        let detail: String = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .or_else(|| v.pointer("/error"))
                    .or_else(|| v.pointer("/message"))
                    .and_then(|m| m.as_str().map(String::from))
            })
            .unwrap_or_else(|| body.to_string());
        // A provider that repeats the key it refused does not get it into a log line.
        let detail = if self.api_key.is_empty() { detail } else { detail.replace(&self.api_key, "[key]") };
        let detail: String = detail
            .chars()
            .take(200)
            .collect();
        let hint = match status.as_u16() {
            401 | 403 if self.wire == Wire::Messages => "the provider refused the API key: check the key",
            401 | 403 =>"the provider refused the API key: check the key and how it is sent (Bearer, or api-key for Azure)",
            404 => "not found: check the base URL and that the model id is exactly as the provider lists it",
            408 | 504 => "the provider timed out",
            429 => "rate limited or out of quota at the provider; parsing continues without the assist",
            500..=599 => "the provider had an internal error",
            _ => "the provider rejected the request",
        };
        anyhow::Error::new(HttpStatus(status.as_u16())).context(format!("LLM HTTP {status}: {hint}. {detail}"))
    }

    /// One chat completion that must answer with a JSON object.
    ///
    /// Sends `response_format: json_schema`, `temperature: 0`, `max_tokens`
    /// and, with `disable_thinking`, `reasoning_effort: "none"`. A 400/422
    /// that names one of those fields drops it; one that names none steps
    /// the response format down (schema → json_object → none). Each step is
    /// remembered for the life of the client. Temperature 0: the same email
    /// should get the same answer.
    pub async fn chat_json(
        &self,
        system: &str,
        user: &str,
        schema: &serde_json::Value,
        max_tokens: u32,
    ) -> Result<serde_json::Value> {
        Ok(self.chat_json_usage(system, user, schema, max_tokens).await?.0)
    }

    /// [`Self::chat_json`], and the tokens the provider says it counted
    /// (0 when the answer carries no `usage`).
    pub async fn chat_json_usage(
        &self,
        system: &str,
        user: &str,
        schema: &serde_json::Value,
        max_tokens: u32,
    ) -> Result<(serde_json::Value, Usage)> {
        let (answer, usage) = self.chat_json_counted(system, user, schema, max_tokens).await;
        Ok((answer?, usage))
    }

    /// [`Self::chat_json_usage`], with the tokens of an answer that could not
    /// be used too: they were paid for (P23.1).
    pub async fn chat_json_counted(
        &self,
        system: &str,
        user: &str,
        schema: &serde_json::Value,
        max_tokens: u32,
    ) -> (Result<serde_json::Value>, Usage) {
        let mut usage = Usage::default();
        let answer = match self.wire {
            Wire::Chat => self.ask_chat(system, user, schema, max_tokens, &mut usage).await,
            Wire::Messages => self.ask_messages(system, user, schema, max_tokens, &mut usage).await,
        };
        (answer, usage)
    }

    /// One call to Anthropic's Messages API (P23.1). `system` is the cached
    /// prefix: the same bytes on every call. A 400 that names an optional
    /// field drops that field for the life of the client.
    async fn ask_messages(
        &self,
        system: &str,
        user: &str,
        schema: &serde_json::Value,
        max_tokens: u32,
        usage: &mut Usage,
    ) -> Result<serde_json::Value> {
        let budget = max_tokens.max(MESSAGES_MIN_TOKENS);
        let effort = self.reasoning_effort.as_deref().filter(|e| EFFORTS.contains(e)).unwrap_or("low");
        let on = |refused: &AtomicBool| !refused.load(Ordering::Relaxed);
        for attempt in 1..=3 {
            let (send_effort, send_format) = (on(&self.no_effort), on(&self.no_output_format));
            let (send_cache, send_ttl) = (on(&self.no_cache_control), on(&self.no_cache_ttl));
            let mut block = serde_json::json!({ "type": "text", "text": system });
            if send_cache {
                block["cache_control"] = serde_json::json!({ "type": "ephemeral" });
                if send_ttl {
                    block["cache_control"]["ttl"] = serde_json::json!("1h");
                }
            }
            let mut payload = serde_json::json!({
                "model": self.model,
                "max_tokens": budget,
                "system": [block],
                "messages": [{ "role": "user", "content": user }],
            });
            if send_effort {
                payload["output_config"]["effort"] = serde_json::json!(effort);
            }
            if send_format {
                payload["output_config"]["format"] = serde_json::json!({ "type": "json_schema", "schema": schema });
            }
            let resp = self
                .authed(self.client.post(&self.endpoint))
                .json(&payload)
                .send()
                .await
                .with_context(|| format!("LLM unreachable at {}", self.endpoint))?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                if status.as_u16() == 400 && attempt < 3 {
                    // The narrowest name first: an error about the ttl names cache_control too.
                    let drop: &[&AtomicBool] = if send_effort && names_field(&body, "effort") {
                        &[&self.no_effort]
                    } else if send_cache && send_ttl && names_field(&body, "ttl") {
                        &[&self.no_cache_ttl]
                    } else if send_cache && names_field(&body, "cache_control") {
                        &[&self.no_cache_control]
                    } else if send_format && names_field(&body, "format") {
                        &[&self.no_output_format]
                    } else if (send_effort || send_format) && names_field(&body, "output_config") {
                        &[&self.no_effort, &self.no_output_format]
                    } else {
                        &[]
                    };
                    if !drop.is_empty() {
                        drop.iter().for_each(|f| f.store(true, Ordering::Relaxed));
                        info!("LLM at {} refused a request field; retrying without it", self.endpoint);
                        continue;
                    }
                }
                return Err(self.explain(status, &body));
            }
            let data: serde_json::Value = resp.json().await.context("LLM answer is not JSON")?;
            *usage = Usage {
                prompt_tokens: token_count(&data, "/usage/input_tokens"),
                completion_tokens: token_count(&data, "/usage/output_tokens"),
                cached_tokens: token_count(&data, "/usage/cache_read_input_tokens"),
                cache_write_tokens: token_count(&data, "/usage/cache_creation_input_tokens"),
            };
            let stop = data.get("stop_reason").and_then(|v| v.as_str()).unwrap_or_default();
            if stop == "refusal" {
                return Err(malformed("the model declined the mail".into()));
            }
            // Text blocks only: a thinking block may stand before them.
            let text: String = data
                .get("content")
                .and_then(|c| c.as_array())
                .into_iter()
                .flatten()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect();
            return match extract_json_object(&text) {
                Ok(v) => Ok(v),
                Err(_) if stop == "max_tokens" => Err(malformed(format!(
                    "the model used its whole budget of {budget} tokens before it finished its answer: raise the token limit"
                ))),
                Err(_) if text.trim().is_empty() => Err(malformed("LLM answer is empty".into())),
                Err(e) => Err(e),
            };
        }
        bail!("LLM at {} kept refusing the request", self.endpoint)
    }

    /// One call in OpenAI's chat completions form.
    async fn ask_chat(
        &self,
        system: &str,
        user: &str,
        schema: &serde_json::Value,
        max_tokens: u32,
        usage: &mut Usage,
    ) -> Result<serde_json::Value> {
        for _attempt in 0..6 {
            let mut payload = serde_json::json!({
                "model": self.model,
                "messages": [
                    {"role": "system", "content": system},
                    {"role": "user", "content": user}
                ],
                "stream": false,
            });
            let effort = match &self.reasoning_effort {
                Some(e) => Some(e.as_str()),
                None => self.disable_thinking.then_some("none"),
            };
            let sent_reasoning = effort.is_some() && !self.no_reasoning_param.load(Ordering::Relaxed);
            if let (true, Some(e)) = (sent_reasoning, effort) {
                payload["reasoning_effort"] = serde_json::json!(e);
            }
            let sent_temperature = !self.no_temperature.load(Ordering::Relaxed);
            if sent_temperature {
                payload["temperature"] = serde_json::json!(0);
            }
            let tokens_field = if self.use_max_completion_tokens.load(Ordering::Relaxed) {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            payload[tokens_field] = serde_json::json!(max_tokens);
            let use_schema = !self.no_json_schema.load(Ordering::Relaxed);
            let use_format = !self.no_response_format.load(Ordering::Relaxed);
            if use_format {
                payload["response_format"] = if use_schema {
                    serde_json::json!({ "type": "json_schema", "json_schema": { "name": "assist", "schema": schema } })
                } else {
                    serde_json::json!({ "type": "json_object" })
                };
            }

            let resp = self
                .authed(self.client.post(&self.endpoint))
                .json(&payload)
                .send()
                .await
                .with_context(|| format!("LLM unreachable at {}", self.endpoint))?;
            let status = resp.status();
            if status.as_u16() == 400 || status.as_u16() == 422 {
                let body = resp.text().await.unwrap_or_default();
                let lower = body.to_ascii_lowercase();
                if sent_reasoning && lower.contains("reasoning") {
                    self.no_reasoning_param.store(true, Ordering::Relaxed);
                } else if sent_temperature && lower.contains("temperature") {
                    self.no_temperature.store(true, Ordering::Relaxed);
                } else if tokens_field == "max_tokens" && lower.contains("max_tokens") {
                    self.use_max_completion_tokens.store(true, Ordering::Relaxed);
                } else if use_format && use_schema {
                    self.no_json_schema.store(true, Ordering::Relaxed);
                } else if use_format {
                    self.no_response_format.store(true, Ordering::Relaxed);
                } else if sent_reasoning {
                    self.no_reasoning_param.store(true, Ordering::Relaxed);
                } else {
                    return Err(self.explain(status, &body));
                }
                info!("LLM at {} refused a request field; retrying without it", self.endpoint);
                continue;
            }
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                return Err(self.explain(status, &body));
            }
            let data: serde_json::Value = resp.json().await.context("LLM answer is not JSON")?;
            *usage = Usage {
                prompt_tokens: token_count(&data, "/usage/prompt_tokens"),
                completion_tokens: token_count(&data, "/usage/completion_tokens"),
                ..Usage::default()
            };
            let choice = data.pointer("/choices/0").ok_or_else(|| malformed("LLM answer has no choices".into()))?;
            let content = message_text(choice.pointer("/message/content"));
            if content.trim().is_empty() {
                if choice.pointer("/finish_reason").and_then(|v| v.as_str()) == Some("length") {
                    return Err(malformed(format!(
                        "the model used its whole budget of {max_tokens} tokens without answering (thinking?): \
                         turn on \"Disable thinking\" or raise the token limit"
                    )));
                }
                return Err(malformed("LLM answer is empty".into()));
            }
            return extract_json_object(&content);
        }
        bail!("LLM at {} kept refusing the request", self.endpoint)
    }

    /// Model ids the server offers (`GET …/models`), for the admin panel.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        let url = match self.wire {
            Wire::Chat => self.endpoint.replace("/chat/completions", "/models"),
            Wire::Messages => self.endpoint.replace("/v1/messages", "/v1/models"),
        };
        let resp = self
            .authed(self.client.get(&url))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .with_context(|| format!("LLM unreachable at {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(self.explain(status, &body));
        }
        let data: serde_json::Value = resp.json().await.context("model list is not JSON")?;
        let mut ids: Vec<String> = data
            .get("data")
            .or_else(|| data.get("models"))
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|m| m.get("id").or_else(|| m.get("name")).and_then(|v| v.as_str()))
                    .map(|s| s.trim_start_matches("models/").to_string())
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Reachable, and the key (if any) accepted.
    pub async fn ping(&self) -> bool {
        self.list_models().await.is_ok()
    }
}

/// A message's text: a plain string, or the text parts of a content array
/// (some providers answer in parts).
fn message_text(content: Option<&serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P18.30: a failed call is told apart for the assist journal.
    #[tokio::test]
    async fn a_failure_is_named_by_its_kind() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket); // never answered
            }
        });
        let schema = serde_json::json!({"type": "object"});
        let hung = LlmClient::with_timeout(&format!("http://{addr}/v1"), "m", Duration::from_secs(1));
        let e = hung.chat_json("s", "u", &schema, 10).await.unwrap_err();
        assert_eq!(failure_kind(&e), "timeout", "{e:#}");

        let closed = LlmClient::with_timeout("http://127.0.0.1:9/v1", "m", Duration::from_secs(5));
        let e = closed.chat_json("s", "u", &schema, 10).await.unwrap_err();
        assert_eq!(failure_kind(&e), "unreachable", "{e:#}");

        assert_eq!(failure_kind(&extract_json_object("not json").unwrap_err()), "malformed");
        assert_eq!(failure_kind(&malformed("LLM answer is empty".into())), "malformed");
        let http = anyhow::Error::new(HttpStatus(401)).context("LLM HTTP 401 Unauthorized");
        assert_eq!(failure_kind(&http), "http_error");
        assert_eq!(failure_kind(&anyhow::anyhow!("something else")), "http_error");
    }

    /// P18.30 (HANDOFF §4.11): the error of a malformed answer, which is
    /// logged, carries its length and never its text.
    #[test]
    fn a_malformed_answer_is_not_in_its_error() {
        let e = extract_json_object("MARKER9 not json at all").unwrap_err();
        let text = format!("{e:#} {e:?}");
        assert!(!text.contains("MARKER9"), "{text}");
        assert!(text.contains("LLM answer is not a JSON object (23 characters)"), "{text}");
    }
}
