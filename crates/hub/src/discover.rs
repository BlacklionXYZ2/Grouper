//! Model discovery, chat filtering, and built-in price lookup per provider preset.
//!
//! Fetches the provider's native model listing endpoint, filters out non-chat models
//! (embeddings, TTS, audio, image/video generation, moderation, legacy completions),
//! and fills prices (USD per million tokens) from OpenRouter's catalog, xAI's list
//! response, or the compiled-in [`prices.json`] prefix table.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::{self, CatalogModel};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const MAX_PAGES: usize = 100;
const PRICES_JSON: &str = include_str!("prices.json");

const NON_CHAT_SUBSTRINGS: &[&str] = &[
    "embed",
    "tts",
    "whisper",
    "transcribe",
    "audio",
    "realtime",
    "dall-e",
    "image",
    "imagen",
    "veo",
    "sora",
    "moderation",
    "rerank",
    "aqa",
    "instruct",
    "babbage",
    "davinci",
];

/// Supported provider discovery presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    Anthropic,
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "openrouter")]
    OpenRouter,
    Gemini,
    Xai,
    #[serde(rename = "deepseek")]
    DeepSeek,
    Kimi,
    #[serde(rename = "minimax")]
    MiniMax,
    Alibaba,
    Groq,
    Mistral,
    Together,
    Fireworks,
    Perplexity,
    Generic,
}

impl Preset {
    /// Canonical preset identifier string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
            Self::Gemini => "gemini",
            Self::Xai => "xai",
            Self::DeepSeek => "deepseek",
            Self::Kimi => "kimi",
            Self::MiniMax => "minimax",
            Self::Alibaba => "alibaba",
            Self::Groq => "groq",
            Self::Mistral => "mistral",
            Self::Together => "together",
            Self::Fireworks => "fireworks",
            Self::Perplexity => "perplexity",
            Self::Generic => "generic",
        }
    }

    /// Default API base URL for presets with a fixed upstream host.
    pub fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some("https://api.anthropic.com"),
            Self::OpenAi => Some("https://api.openai.com/v1"),
            Self::OpenRouter => Some("https://openrouter.ai/api/v1"),
            Self::Gemini => Some("https://generativelanguage.googleapis.com/v1beta/openai"),
            Self::Xai => Some("https://api.x.ai/v1"),
            Self::DeepSeek => Some("https://api.deepseek.com/v1"),
            Self::Kimi => Some("https://api.moonshot.ai/v1"),
            Self::MiniMax => Some("https://api.minimax.io/v1"),
            Self::Alibaba => Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"),
            Self::Groq => Some("https://api.groq.com/openai/v1"),
            Self::Mistral => Some("https://api.mistral.ai/v1"),
            Self::Together => Some("https://api.together.xyz/v1"),
            Self::Fireworks => Some("https://api.fireworks.ai/inference/v1"),
            Self::Perplexity => Some("https://api.perplexity.ai"),
            Self::Generic => None,
        }
    }

    /// Choose preset from an explicit `options.preset`, else `base_url` host, else `Generic`.
    pub fn resolve(options_preset: Option<&str>, base_url: Option<&str>) -> Self {
        if let Some(raw) = options_preset.map(str::trim).filter(|s| !s.is_empty())
            && let Ok(preset) = Self::from_str(raw)
        {
            return preset;
        }
        if let Some(url) = base_url.map(str::trim).filter(|s| !s.is_empty())
            && let Some(host) = Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        {
            return match host.as_str() {
                "api.anthropic.com" | "anthropic.com" => Self::Anthropic,
                "api.openai.com" => Self::OpenAi,
                h if h == "openrouter.ai" || h.ends_with(".openrouter.ai") => Self::OpenRouter,
                "generativelanguage.googleapis.com" => Self::Gemini,
                "api.x.ai" => Self::Xai,
                "api.deepseek.com" => Self::DeepSeek,
                "api.moonshot.ai" | "api.moonshot.cn" => Self::Kimi,
                "api.minimax.io" | "api.minimaxi.chat" => Self::MiniMax,
                "dashscope-intl.aliyuncs.com" | "dashscope.aliyuncs.com" => Self::Alibaba,
                "api.groq.com" => Self::Groq,
                "api.mistral.ai" => Self::Mistral,
                "api.together.xyz" => Self::Together,
                "api.fireworks.ai" => Self::Fireworks,
                "api.perplexity.ai" => Self::Perplexity,
                _ => Self::Generic,
            };
        }
        Self::Generic
    }
}

impl FromStr for Preset {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "anthropic" => Ok(Self::Anthropic),
            "openai" | "open_ai" => Ok(Self::OpenAi),
            "openrouter" | "open_router" => Ok(Self::OpenRouter),
            "gemini" | "google" | "google_gemini" => Ok(Self::Gemini),
            "xai" | "x.ai" | "grok" => Ok(Self::Xai),
            "deepseek" | "deep_seek" => Ok(Self::DeepSeek),
            "kimi" | "moonshot" => Ok(Self::Kimi),
            "minimax" => Ok(Self::MiniMax),
            "alibaba" | "qwen" | "dashscope" => Ok(Self::Alibaba),
            "groq" => Ok(Self::Groq),
            "mistral" => Ok(Self::Mistral),
            "together" => Ok(Self::Together),
            "fireworks" => Ok(Self::Fireworks),
            "perplexity" => Ok(Self::Perplexity),
            "generic" => Ok(Self::Generic),
            other => bail!("unknown discovery preset {other:?}"),
        }
    }
}

/// Whether a model supports tool/function calling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolsSupport {
    Yes,
    No,
    Unknown,
}

/// Origin of the model's pricing information.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriceSource {
    Catalog,
    Xai,
    Table,
    None,
}

/// One model discovered from a provider's listing endpoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub display_name: Option<String>,
    pub context_window: u64,
    /// USD per million input tokens (`None` when `price_source == PriceSource::None`).
    pub input_price: Option<f64>,
    /// USD per million output tokens (`None` when `price_source == PriceSource::None`).
    pub output_price: Option<f64>,
    /// USD per million cached input read tokens.
    pub cache_read_price: Option<f64>,
    /// USD per million cached input write tokens.
    pub cache_write_price: Option<f64>,
    pub modalities: Vec<String>,
    pub chat_capable: bool,
    pub free: bool,
    pub tools: ToolsSupport,
    pub price_source: PriceSource,
    /// Relative capability rank from the built-in price table (lower = higher-ranked).
    pub rank: Option<u32>,
    /// Use-case summary drafted from OpenRouter's model card description, if any.
    pub use_cases_draft: Option<String>,
}

/// Listing outcome including how many non-chat models were filtered out.
#[derive(Clone, Debug, PartialEq)]
pub struct DiscoverResult {
    pub models: Vec<DiscoveredModel>,
    pub filtered: usize,
}

/// Built-in price table entry (`crates/hub/src/prices.json`).
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct PriceEntry {
    pub input: f64,
    pub output: f64,
    #[serde(default)]
    pub cache_read: Option<f64>,
    #[serde(default)]
    pub cache_write: Option<f64>,
    pub context_window: u64,
    pub tools: bool,
    #[serde(default)]
    pub rank: Option<u32>,
}

fn price_table() -> &'static Vec<(String, PriceEntry)> {
    static TABLE: OnceLock<Vec<(String, PriceEntry)>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let raw: HashMap<String, PriceEntry> =
            serde_json::from_str(PRICES_JSON).expect("compiled-in prices.json must be valid");
        let mut entries: Vec<(String, PriceEntry)> =
            raw.into_iter().map(|(k, v)| (k.to_ascii_lowercase(), v)).collect();
        // Sort longest prefix first so dated snapshots inherit their closest family entry.
        entries.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        entries
    })
}

/// Look up a model in the compiled-in price table by longest matching prefix.
pub fn lookup_price(model_id: &str) -> Option<&'static PriceEntry> {
    let lower = model_id.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    price_table().iter().find_map(|(prefix, entry)| {
        let rest = lower.strip_prefix(prefix.as_str())?;
        let boundary = rest.is_empty()
            || matches!(rest.as_bytes()[0], b'-' | b'_' | b'.' | b':' | b'@' | b'/');
        boundary.then_some(entry)
    })
}

/// Check whether a model ID passes the fallback non-chat deny-list.
pub fn passes_chat_denylist(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    !NON_CHAT_SUBSTRINGS.iter().any(|needle| lower.contains(needle))
}

/// Filter a parsed listing to chat-capable models, returning `(kept, filtered_count)`.
pub fn filter_chat_models(models: Vec<DiscoveredModel>) -> (Vec<DiscoveredModel>, usize) {
    let total = models.len();
    let kept: Vec<DiscoveredModel> = models.into_iter().filter(|m| m.chat_capable).collect();
    let filtered = total - kept.len();
    (kept, filtered)
}

/// Fetch and filter chat-capable models for a provider preset.
///
/// Never logs or embeds `api_key` in error messages.
pub async fn discover(
    preset: Preset,
    base_url: Option<&str>,
    api_key: Option<&str>,
) -> Result<Vec<DiscoveredModel>> {
    Ok(discover_detailed(preset, base_url, api_key).await?.models)
}

/// Fetch and filter chat-capable models, also returning how many non-chat models were dropped.
///
/// Never logs or embeds `api_key` in error messages.
pub async fn discover_detailed(
    preset: Preset,
    base_url: Option<&str>,
    api_key: Option<&str>,
) -> Result<DiscoverResult> {
    let base = resolve_base(preset, base_url)?;
    let key = api_key.map(str::trim).filter(|k| !k.is_empty());
    let client = http_client()?;

    let parsed = match preset {
        Preset::Anthropic => fetch_anthropic(&client, &base, key).await?,
        Preset::OpenAi => fetch_openai_like(&client, &base, key, "OpenAI").await?,
        Preset::OpenRouter => fetch_openrouter(&client, &base, key).await?,
        Preset::Gemini => fetch_gemini(&client, &base, key).await?,
        Preset::Xai => fetch_xai(&client, &base, key).await?,
        Preset::DeepSeek => fetch_openai_like(&client, &base, key, "DeepSeek").await?,
        Preset::Kimi => fetch_openai_like(&client, &base, key, "Kimi").await?,
        Preset::MiniMax => fetch_openai_like(&client, &base, key, "MiniMax").await?,
        Preset::Alibaba => fetch_openai_like(&client, &base, key, "Alibaba").await?,
        Preset::Groq => fetch_openai_like(&client, &base, key, "Groq").await?,
        Preset::Mistral => fetch_openai_like(&client, &base, key, "Mistral").await?,
        Preset::Together => fetch_openai_like(&client, &base, key, "Together").await?,
        Preset::Fireworks => fetch_openai_like(&client, &base, key, "Fireworks").await?,
        Preset::Perplexity => fetch_openai_like(&client, &base, key, "Perplexity").await?,
        Preset::Generic => fetch_generic(&client, &base, key).await?,
    };

    let (models, filtered) = filter_chat_models(parsed);
    Ok(DiscoverResult { models, filtered })
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder().timeout(Duration::from_secs(30)).build().context("building HTTP client")
}

fn resolve_base(preset: Preset, base_url: Option<&str>) -> Result<String> {
    let raw = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| preset.default_base_url())
        .with_context(|| format!("preset {} requires a base_url", preset.as_str()))?;
    Ok(raw.trim_end_matches('/').to_string())
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

fn string_array(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn apply_table_defaults(model: &mut DiscoveredModel) {
    let Some(entry) = lookup_price(&model.id) else {
        return;
    };
    if model.context_window == 0 {
        model.context_window = entry.context_window;
    }
    if model.tools == ToolsSupport::Unknown {
        model.tools = if entry.tools { ToolsSupport::Yes } else { ToolsSupport::No };
    }
    if model.rank.is_none() {
        model.rank = entry.rank;
    }
    if model.price_source == PriceSource::None {
        model.input_price = Some(entry.input);
        model.output_price = Some(entry.output);
        model.cache_read_price = entry.cache_read;
        model.cache_write_price = entry.cache_write;
        model.price_source = PriceSource::Table;
    }
}

fn basic_model(id: String, display_name: Option<String>, chat_capable: bool) -> DiscoveredModel {
    let mut model = DiscoveredModel {
        id,
        display_name,
        context_window: 0,
        input_price: None,
        output_price: None,
        cache_read_price: None,
        cache_write_price: None,
        modalities: Vec::new(),
        chat_capable,
        free: false,
        tools: ToolsSupport::Unknown,
        price_source: PriceSource::None,
        rank: None,
        use_cases_draft: None,
    };
    apply_table_defaults(&mut model);
    model
}

async fn get_json(req: reqwest::RequestBuilder, label: &str) -> Result<(StatusCode, Value)> {
    let response = req.send().await.with_context(|| format!("requesting {label}"))?;
    let status = response.status();
    if !status.is_success() {
        return Ok((status, Value::Null));
    }
    let body = response.json::<Value>().await.with_context(|| format!("{label} returned invalid JSON"))?;
    Ok((status, body))
}

async fn fetch_anthropic(client: &reqwest::Client, base: &str, key: Option<&str>) -> Result<Vec<DiscoveredModel>> {
    let list_base = base.strip_suffix("/v1").unwrap_or(base);
    let mut out = Vec::new();
    let mut after_id: Option<String> = None;
    let mut seen_cursors = HashSet::new();

    for _ in 0..MAX_PAGES {
        let mut url = Url::parse(&format!("{list_base}/v1/models"))
            .context("invalid Anthropic base_url")?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("limit", "1000");
            if let Some(cursor) = after_id.as_deref() {
                q.append_pair("after_id", cursor);
            }
        }
        let mut req = client.get(url).header("anthropic-version", ANTHROPIC_VERSION);
        if let Some(k) = key {
            req = req.header("x-api-key", k);
        }
        let (status, body) = get_json(req, "Anthropic /v1/models").await?;
        if !status.is_success() {
            bail!("Anthropic /v1/models returned HTTP {status}");
        }
        out.extend(parse_anthropic_page(&body));
        let has_more = body.get("has_more").and_then(Value::as_bool).unwrap_or(false);
        if !has_more {
            break;
        }
        let next = non_empty_str(body.get("last_id")).or_else(|| {
            body.get("data")
                .and_then(Value::as_array)
                .and_then(|rows| rows.last())
                .and_then(|row| non_empty_str(row.get("id")))
        });
        let Some(cursor) = next else { break };
        if !seen_cursors.insert(cursor.clone()) {
            break;
        }
        after_id = Some(cursor);
    }
    Ok(out)
}

/// Parse one page of Anthropic's `GET /v1/models` response.
pub fn parse_anthropic_page(body: &Value) -> Vec<DiscoveredModel> {
    // VERIFY: Anthropic /v1/models returns id, display_name, created_at with no context or price fields;
    // context_window and prices are populated from prices.json.
    body.get("data")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let id = non_empty_str(row.get("id"))?;
                    let display_name = non_empty_str(row.get("display_name"));
                    let chat_capable = passes_chat_denylist(&id);
                    Some(basic_model(id, display_name, chat_capable))
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn fetch_openai_like(
    client: &reqwest::Client,
    base: &str,
    key: Option<&str>,
    label: &str,
) -> Result<Vec<DiscoveredModel>> {
    let mut req = client.get(format!("{base}/models"));
    if let Some(k) = key {
        req = req.bearer_auth(k);
    }
    let (status, body) = get_json(req, &format!("{label} /models")).await?;
    if !status.is_success() {
        bail!("{label} /models returned HTTP {status}");
    }
    Ok(parse_openai_models(&body))
}

/// Parse a standard OpenAI-shaped `GET /models` response (`data[].id`).
pub fn parse_openai_models(body: &Value) -> Vec<DiscoveredModel> {
    body.get("data")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let id = non_empty_str(row.get("id"))?;
                    let chat_capable = passes_chat_denylist(&id);
                    Some(basic_model(id, None, chat_capable))
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn fetch_openrouter(client: &reqwest::Client, base: &str, key: Option<&str>) -> Result<Vec<DiscoveredModel>> {
    if let Some(k) = key {
        // VERIFY: Prefer GET {base}/models/user when authenticated so account provider preferences apply;
        // fall back to GET {base}/models if /models/user is unsupported on the target server.
        let req = client.get(format!("{base}/models/user")).bearer_auth(k);
        let (status, body) = get_json(req, "OpenRouter /models/user").await?;
        if status.is_success() {
            return Ok(parse_openrouter_discovery(&body));
        }
        if !matches!(status, StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED) {
            bail!("OpenRouter /models/user returned HTTP {status}");
        }
    }

    let mut req = client.get(format!("{base}/models"));
    if let Some(k) = key {
        req = req.bearer_auth(k);
    }
    let (status, body) = get_json(req, "OpenRouter /models").await?;
    if !status.is_success() {
        bail!("OpenRouter /models returned HTTP {status}");
    }
    Ok(parse_openrouter_discovery(&body))
}

/// Parse an OpenRouter `/models` or `/models/user` response by reusing `catalog::parse_openrouter_models`.
pub fn parse_openrouter_discovery(body: &Value) -> Vec<DiscoveredModel> {
    let cards: Vec<CatalogModel> = catalog::parse_openrouter_models(body);
    let raw_rows: Vec<&Value> = body
        .get("data")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter(|row| non_empty_str(row.get("id")).is_some()).collect())
        .unwrap_or_default();

    cards
        .into_iter()
        .zip(raw_rows)
        .map(|(card, row)| openrouter_model_from_card(card, row))
        .collect()
}

fn openrouter_model_from_card(card: CatalogModel, row: &Value) -> DiscoveredModel {
    let display_name = non_empty_str(row.get("name"));
    let output_modalities = row
        .get("architecture")
        .and_then(|a| a.get("output_modalities"))
        .and_then(Value::as_array);
    let chat_capable = output_modalities
        .map(|items| items.iter().any(|v| v.as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case("text"))))
        .unwrap_or(false);

    let tools = match row.get("supported_parameters").and_then(Value::as_array) {
        Some(params) => {
            if params.iter().any(|v| v.as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case("tools"))) {
                ToolsSupport::Yes
            } else {
                ToolsSupport::No
            }
        }
        None => ToolsSupport::Unknown,
    };

    let valid_catalog_prices =
        card.price_error.is_none() && card.input_price.is_some() && card.output_price.is_some();
    let (input_price, output_price, cache_read_price, cache_write_price, price_source, free) =
        if valid_catalog_prices {
            (
                card.input_price,
                card.output_price,
                card.cache_read_price,
                card.cache_write_price,
                PriceSource::Catalog,
                card.free,
            )
        } else {
            (None, None, None, None, PriceSource::None, false)
        };

    let use_cases_draft = (!card.use_cases_draft.is_empty()).then_some(card.use_cases_draft);

    DiscoveredModel {
        id: card.id,
        display_name,
        context_window: card.context_window,
        input_price,
        output_price,
        cache_read_price,
        cache_write_price,
        modalities: card.modalities,
        chat_capable,
        free,
        tools,
        price_source,
        rank: None,
        use_cases_draft,
    }
}

fn gemini_native_base(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/v1beta/openai") {
        format!("{prefix}/v1beta")
    } else if let Some(prefix) = trimmed.strip_suffix("/openai") {
        if prefix.ends_with("/v1beta") { prefix.to_string() } else { format!("{prefix}/v1beta") }
    } else if trimmed.ends_with("/v1beta") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1beta")
    }
}

async fn fetch_gemini(client: &reqwest::Client, base: &str, key: Option<&str>) -> Result<Vec<DiscoveredModel>> {
    let native_base = gemini_native_base(base);
    let mut out = Vec::new();
    let mut page_token: Option<String> = None;
    let mut seen_tokens = HashSet::new();

    for _ in 0..MAX_PAGES {
        let mut url = Url::parse(&format!("{native_base}/models")).context("invalid Gemini base_url")?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("pageSize", "1000");
            if let Some(tok) = page_token.as_deref() {
                q.append_pair("pageToken", tok);
            }
        }
        let mut req = client.get(url);
        if let Some(k) = key {
            req = req.header("x-goog-api-key", k);
        }
        let (status, body) = get_json(req, "Gemini /v1beta/models").await?;
        if !status.is_success() {
            bail!("Gemini /v1beta/models returned HTTP {status}");
        }
        out.extend(parse_gemini_page(&body));
        let Some(next) = non_empty_str(body.get("nextPageToken")) else { break };
        if !seen_tokens.insert(next.clone()) {
            break;
        }
        page_token = Some(next);
    }
    Ok(out)
}

/// Parse one page of Gemini's `GET /v1beta/models` response.
pub fn parse_gemini_page(body: &Value) -> Vec<DiscoveredModel> {
    body.get("models")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let raw_name = non_empty_str(row.get("name"))?;
                    // VERIFY: confirm the stripped Gemini model id (without "models/") is accepted
                    // by Gemini's OpenAI-compatible chat completions endpoint.
                    let id = raw_name.strip_prefix("models/").unwrap_or(&raw_name).trim().to_string();
                    if id.is_empty() {
                        return None;
                    }
                    let display_name = non_empty_str(row.get("displayName"));
                    let context_window = row.get("inputTokenLimit").and_then(Value::as_u64).unwrap_or(0);
                    let methods = string_array(row.get("supportedGenerationMethods"));
                    let chat_capable = methods.iter().any(|m| m == "generateContent");
                    let mut model = basic_model(id, display_name, chat_capable);
                    if context_window > 0 {
                        model.context_window = context_window;
                    }
                    Some(model)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_xai_price(row: &Value, key: &str) -> Option<f64> {
    let raw = row.get(key)?;
    let n = raw.as_f64().or_else(|| raw.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
    // VERIFY: xAI /language-models price fields are in USD cents per 100M tokens
    // (1e-10 USD/token = divide by 10_000.0 for USD per million tokens); verify against live API.
    let per_million = n / 10_000.0;
    (per_million.is_finite() && per_million >= 0.0).then_some(per_million)
}

async fn fetch_xai(client: &reqwest::Client, base: &str, key: Option<&str>) -> Result<Vec<DiscoveredModel>> {
    let mut req = client.get(format!("{base}/language-models"));
    if let Some(k) = key {
        req = req.bearer_auth(k);
    }
    let (status, body) = get_json(req, "xAI /language-models").await?;
    if status.is_success() {
        return Ok(parse_xai_language_models(&body));
    }
    if !matches!(status, StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED) {
        bail!("xAI /language-models returned HTTP {status}");
    }
    fetch_openai_like(client, base, key, "xAI").await
}

/// Parse an xAI `GET /language-models` response.
pub fn parse_xai_language_models(body: &Value) -> Vec<DiscoveredModel> {
    let rows = body
        .get("models")
        .or_else(|| body.get("data"))
        .and_then(Value::as_array);
    let Some(rows) = rows else { return Vec::new() };

    rows.iter()
        .filter_map(|row| {
            let id = non_empty_str(row.get("id"))?;
            let modalities = string_array(row.get("input_modalities"));
            let output_modalities = string_array(row.get("output_modalities"));
            let chat_capable = if output_modalities.is_empty() {
                true
            } else {
                output_modalities.iter().any(|m| m.eq_ignore_ascii_case("text"))
            };

            let input_price = parse_xai_price(row, "prompt_text_token_price");
            let output_price = parse_xai_price(row, "completion_text_token_price");
            let cache_read_price = parse_xai_price(row, "cached_prompt_text_token_price");
            let has_xai_prices = input_price.is_some() && output_price.is_some();

            let mut model = DiscoveredModel {
                id,
                display_name: None,
                context_window: 0,
                input_price: if has_xai_prices { input_price } else { None },
                output_price: if has_xai_prices { output_price } else { None },
                cache_read_price: if has_xai_prices { cache_read_price } else { None },
                cache_write_price: None,
                modalities,
                chat_capable,
                free: false,
                tools: ToolsSupport::Unknown,
                price_source: if has_xai_prices { PriceSource::Xai } else { PriceSource::None },
                rank: None,
                use_cases_draft: None,
            };
            apply_table_defaults(&mut model);
            Some(model)
        })
        .collect()
}

async fn fetch_generic(client: &reqwest::Client, base: &str, key: Option<&str>) -> Result<Vec<DiscoveredModel>> {
    let mut req = client.get(format!("{base}/models"));
    if let Some(k) = key {
        req = req.bearer_auth(k);
    }
    let (status, body) = get_json(req, "Generic /models").await?;
    if !status.is_success() {
        bail!("Generic /models returned HTTP {status}");
    }
    Ok(parse_generic_models(&body))
}

/// Parse a generic OpenAI-compatible `/models` response (`data[]`, `models[]`, or bare array).
pub fn parse_generic_models(body: &Value) -> Vec<DiscoveredModel> {
    // VERIFY: confirm bare-array and top-level `models` response shapes for LM Studio and Ollama.
    let rows = if let Some(arr) = body.as_array() {
        arr
    } else if let Some(arr) = body.get("data").and_then(Value::as_array) {
        arr
    } else if let Some(arr) = body.get("models").and_then(Value::as_array) {
        arr
    } else {
        return Vec::new();
    };

    rows.iter()
        .filter_map(|row| {
            let id = if let Some(s) = row.as_str() {
                let s = s.trim();
                (!s.is_empty()).then(|| s.to_string())?
            } else {
                non_empty_str(row.get("id"))
                    .or_else(|| non_empty_str(row.get("name")))
                    .or_else(|| non_empty_str(row.get("model")))?
            };
            let chat_capable = passes_chat_denylist(&id);
            Some(basic_model(id, None, chat_capable))
        })
        .collect()
}

