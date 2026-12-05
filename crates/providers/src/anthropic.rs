//! Claude Messages API (raw HTTP; there is no official Rust SDK).

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::*;

const API_VERSION: &str = "2026-10-21";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MAX_CONTENT_BLOCKS: usize = 1024;

pub struct Anthropic {
    id: String,
    base: String,
    key: String,
    fallbacks: bool,
    client: reqwest::Client,
}

impl Anthropic {
    pub fn new(cfg: &ProviderConfig) -> Result<Self, ProviderError> {
        let key = cfg.api_key.clone().filter(|k| !k.is_empty()).ok_or_else(|| ProviderError::NoKey(cfg.id.clone()))?;
        Ok(Self {
            id: cfg.id.clone(),
            base: cfg.base_url.clone().unwrap_or_else(|| "https://api.anthropic.com".into()),
            key,
            // Server-side fallback when a safety classifier declines a request.
            fallbacks: opt_bool(&cfg.options, "fallbacks", true),
            client: http_client(),
        })
    }
}

fn block_to_json(b: &Block) -> Value {
    match b {
        Block::Text { text } => json!({"type": "text", "text": text}),
        Block::ToolUse { id, name, input } => json!({"type": "tool_use", "id": id, "name": name, "input": input}),
        Block::ToolResult { tool_use_id, content, is_error } => {
            json!({"type": "tool_result", "tool_use_id": tool_use_id, "content": content, "is_error": is_error})
        }
    }
}

fn message_to_json(m: &Message) -> Value {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let content = match &m.raw {
        // Replay exactly what Claude returned, thinking blocks included.
        Some(raw) if raw.kind == "anthropic" => raw.value.clone(),
        _ => Value::Array(m.content.iter().map(block_to_json).collect()),
    };
    json!({"role": role, "content": content})
}

pub(crate) fn parse_content(content: &Value) -> Vec<Block> {
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| match b.get("type")?.as_str()? {
                    "text" => Some(Block::Text { text: b.get("text")?.as_str()?.to_string() }),
                    "tool_use" => Some(Block::ToolUse {
                        id: b.get("id")?.as_str()?.to_string(),
                        name: b.get("name")?.as_str()?.to_string(),
                        input: b.get("input").cloned().unwrap_or(json!({})),
                    }),
                    _ => None, // thinking etc. live only in `raw`
                })
                .collect()
        })
        .unwrap_or_default()
}

impl Anthropic {
    fn request(&self, req: &Request, stream: bool) -> (reqwest::RequestBuilder, Value) {
        let mut body = json!({
            "model": req.model,
            "max_tokens": req.max_tokens,
            "messages": req.messages.iter().map(message_to_json).collect::<Vec<_>>(),
        });
        if !req.system.is_empty() {
            body["system"] = json!(req.system);
        }
        if !req.tools.is_empty() {
            body["tools"] = json!(req.tools);
        }
        if stream {
            body["stream"] = json!(true);
        }
        let mut http = self
            .client
            .post(format!("{}/v1/messages", self.base.trim_end_matches('/')))
            .header("x-api-key", &self.key)
            .header("anthropic-version", API_VERSION);
        if self.fallbacks {
            body["fallbacks"] = json!("default");
            http = http.header("anthropic-beta", FALLBACK_BETA);
        }
        (http, body)
    }
}

/// A Messages API response body (or a streamed one, reassembled) as a [`Response`].
fn parse_message(provider: &str, v: &Value) -> Result<Response, ProviderError> {
    let bad = |m: &str| ProviderError::BadResponse { provider: provider.into(), message: m.into() };
    let content = v.get("content").ok_or_else(|| bad("no content"))?;
    let stop = match v.get("stop_reason").and_then(Value::as_str).unwrap_or("") {
        "end_turn" | "stop_sequence" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "refusal" => StopReason::Refusal,
        other => StopReason::Other(other.to_string()),
    };
    let u = v.get("usage").cloned().unwrap_or(json!({}));
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    Ok(Response {
        model: None,
        message: Message {
            role: Role::Assistant,
            content: parse_content(content),
            raw: Some(RawContent { kind: "anthropic".into(), value: content.clone() }),
        },
        stop,
        usage: Usage {
            input_tokens: n("input_tokens"),
            output_tokens: n("output_tokens"),
            cache_read_tokens: n("cache_read_input_tokens"),
            cache_write_tokens: n("cache_creation_input_tokens"),
        },
    })
}

/// Rebuilds the non-streaming message body from the Messages API's stream events.
#[derive(Default)]
struct StreamAssembler {
    message: Value,
    blocks: Vec<Value>,
    /// `input_json_delta` fragments per block index, parsed when the block stops.
    partial_json: std::collections::HashMap<usize, String>,
    text_blocks: usize,
    done: bool,
}

fn append_str(block: &mut Value, key: &str, s: &str) {
    match block.get_mut(key) {
        Some(Value::String(existing)) => existing.push_str(s),
        _ => block[key] = json!(s),
    }
}

/// An `error` event in the stream. Overloads and server errors stay retryable
/// (the retry wrapper still won't retry once text has been shown).
fn stream_error(provider: &str, err: &Value) -> ProviderError {
    let status = match err.get("type").and_then(Value::as_str).unwrap_or("") {
        "overloaded_error" => 529,
        "rate_limit_error" => 429,
        "api_error" => 500,
        "timeout_error" => 504,
        _ => return ProviderError::BadResponse { provider: provider.into(), message: err.to_string() },
    };
    ProviderError::Http { provider: provider.into(), status, body: err.to_string() }
}

fn block_index(provider: &str, v: &Value, context: &str) -> Result<usize, ProviderError> {
    let bad = |m: String| ProviderError::BadResponse { provider: provider.into(), message: m };
    let raw = v.get("index").and_then(Value::as_u64).ok_or_else(|| bad(format!("{context} without index: {v}")))?;
    let i = usize::try_from(raw).map_err(|_| bad(format!("{context} index {raw} out of range")))?;
    if i >= MAX_CONTENT_BLOCKS {
        return Err(bad(format!("{context} index {i} exceeds maximum of {MAX_CONTENT_BLOCKS} blocks")));
    }
    Ok(i)
}

impl StreamAssembler {
    /// Handle one event's data. Returns true at `message_stop`.
    fn handle(&mut self, provider: &str, v: &Value, on_delta: OnDelta<'_>) -> Result<bool, ProviderError> {
        let bad = |m: String| ProviderError::BadResponse { provider: provider.into(), message: m };
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => self.message = v.get("message").cloned().unwrap_or(json!({})),
            "content_block_start" => {
                let i = block_index(provider, v, "block start")?;
                let block = v.get("content_block").cloned().unwrap_or(json!({}));
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        // Message::text joins text blocks with '\n'; stream the same.
                        if self.text_blocks > 0 {
                            on_delta(Delta::Text("\n".into()));
                        }
                        self.text_blocks += 1;
                        if let Some(t) = block.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                            on_delta(Delta::Text(t.into()));
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = block.get("thinking").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                            on_delta(Delta::Thinking(t.into()));
                        }
                    }
                    _ => {}
                }
                if self.blocks.len() <= i {
                    self.blocks.resize(i + 1, Value::Null);
                }
                self.blocks[i] = block;
            }
            "content_block_delta" => {
                let i = block_index(provider, v, "delta")?;
                let block = self
                    .blocks
                    .get_mut(i)
                    .filter(|b| !b.is_null())
                    .ok_or_else(|| bad(format!("delta for unknown block {i}")))?;
                let d = v.get("delta").cloned().unwrap_or(json!({}));
                let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                match d.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        let t = s("text");
                        append_str(block, "text", &t);
                        if !t.is_empty() {
                            on_delta(Delta::Text(t));
                        }
                    }
                    "thinking_delta" => {
                        let t = s("thinking");
                        append_str(block, "thinking", &t);
                        if !t.is_empty() {
                            on_delta(Delta::Thinking(t));
                        }
                    }
                    "signature_delta" => append_str(block, "signature", &s("signature")),
                    "input_json_delta" => self.partial_json.entry(i).or_default().push_str(&s("partial_json")),
                    "citations_delta" => {
                        if let Some(c) = d.get("citation") {
                            match block.get_mut("citations") {
                                Some(Value::Array(list)) => list.push(c.clone()),
                                _ => block["citations"] = json!([c]),
                            }
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let i = block_index(provider, v, "block stop")?;
                if let (Some(json), Some(block)) = (self.partial_json.remove(&i), self.blocks.get_mut(i)) {
                    block["input"] = if json.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&json).unwrap_or_else(|_| json!({ "_unparsed_input": json }))
                    };
                }
            }
            "message_delta" => {
                if let Some(Value::Object(d)) = v.get("delta") {
                    for (k, val) in d {
                        self.message[k] = val.clone();
                    }
                }
                // Usage counts in message_delta are cumulative: they replace message_start's.
                if let Some(Value::Object(u)) = v.get("usage") {
                    if !self.message.get("usage").is_some_and(Value::is_object) {
                        self.message["usage"] = json!({});
                    }
                    for (k, val) in u.iter().filter(|(_, val)| !val.is_null()) {
                        self.message["usage"][k] = val.clone();
                    }
                }
            }
            "message_stop" => {
                self.done = true;
                return Ok(true);
            }
            "error" => return Err(stream_error(provider, v.get("error").unwrap_or(v))),
            _ => {} // ping, and event types added later
        }
        Ok(false)
    }

    /// The message body as the non-streaming API would have returned it.
    fn finish(mut self, provider: &str) -> Result<Value, ProviderError> {
        if !self.done {
            return Err(ProviderError::Network {
                provider: provider.into(),
                message: "the response stream ended before message_stop".into(),
            });
        }
        self.message["content"] = Value::Array(self.blocks.into_iter().filter(|b| !b.is_null()).collect());
        Ok(self.message)
    }
}

#[async_trait]
impl Provider for Anthropic {
    async fn complete(&self, req: &Request) -> Result<Response, ProviderError> {
        let (http, body) = self.request(req, false);
        let v = post_json(&self.id, http, &body).await?;
        parse_message(&self.id, &v)
    }

    async fn complete_stream(&self, req: &Request, on_delta: OnDelta<'_>) -> Result<Response, ProviderError> {
        let (http, body) = self.request(req, true);
        let mut asm = StreamAssembler::default();
        let streamed = sse::post_sse(&self.id, http, &body, |ev| {
            let data: Value = serde_json::from_str(&ev.data).map_err(|e| ProviderError::BadResponse {
                provider: self.id.clone(),
                message: format!("bad stream event {:?}: {e}", ev.event),
            })?;
            asm.handle(&self.id, &data, on_delta)
        })
        .await?;
        match streamed {
            sse::Streamed::Json(v) => {
                // The server ignored "stream": show the whole text at once.
                let resp = parse_message(&self.id, &v)?;
                let text = resp.message.text();
                if !text.is_empty() {
                    on_delta(Delta::Text(text));
                }
                Ok(resp)
            }
            sse::Streamed::Events => parse_message(&self.id, &asm.finish(&self.id)?),
        }
    }
}

