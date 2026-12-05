//! Model registry hub glue: `Db` wrappers, orchestrator tools (`grade_thread`,
//! `propose_use_cases`) and HTTP routes (`/v1/registry/*`, `/v1/threads/{id}/rating`).
//!
//! Schema/migrations, stats, routing, proposals and priority rules live in [`core_registry`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use core_agent::{Tool, ToolOutput};
use core_protocol::{ModelEntry, OutcomeStats, PriorityRule, RegistryProposal, RegistryStats, RuleInput, RuleSpec, ToolDef};
pub use core_registry::{
    By, MIN_ROUTING_RUNS, PROPOSAL_HIGH, PROPOSAL_LOW, PROPOSAL_MIN_RUNS, Route, TASK_TYPES, clean_tags,
    format_duration_s, is_local_url, probe_overview_line, stats_line, validate_rule,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::db::Db;
use crate::server::{Hub, err};

impl Db {
    // ---- thread metadata and outcomes

    /// Remember what kind of work a thread is, for its outcome later.
    pub fn set_thread_meta(&self, thread_id: &str, task_type: &str, tags: &[String]) {
        core_registry::set_thread_meta(&self.c(), thread_id, task_type, tags);
    }

    /// (task type, tags) given when the thread started.
    pub fn thread_meta(&self, thread_id: &str) -> Option<(String, Vec<String>)> {
        core_registry::thread_meta(&self.c(), thread_id)
    }

    /// Record how a finished thread went: status, duration, and its cost and tokens
    /// from the usage table. Once per thread; then checks whether the model's use
    /// cases should change. Returns false if the thread isn't finished or was recorded.
    pub fn record_outcome(&self, thread_id: &str) -> bool {
        let Some(mut t) = self.thread(thread_id) else { return false };
        let models = self.models();
        // A free model swapped for another mid-thread: the outcome belongs to the model
        // that wrote most of the thread's output, if it is registered.
        if let Some(answered) = self.main_answering_model(thread_id)
            && let Some(m) = models.iter().find(|m| m.provider_id == answered.0 && m.model == answered.1)
        {
            t.model = m.id.clone();
        }
        let model = models.into_iter().find(|m| m.id == t.model);
        core_registry::record_thread_outcome(&self.c(), &t, model.as_ref())
    }

    /// The (provider, provider model name) with the most output tokens in a thread's usage.
    fn main_answering_model(&self, thread_id: &str) -> Option<(String, String)> {
        self.c()
            .query_row(
                "SELECT provider_id, model FROM usage WHERE thread_id = ?1 GROUP BY provider_id, model
                   ORDER BY SUM(output_tokens) DESC, MAX(id) DESC LIMIT 1",
                [thread_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()
    }

    /// Record one deterministic probe outcome into `thread_outcomes` with `source = 'probe'`,
    /// distinguishable from real thread outcomes.
    #[allow(clippy::too_many_arguments)]
    pub fn record_probe_outcome(
        &self,
        probe_run_id: &str,
        model_id: &str,
        device_id: &str,
        task_type: &str,
        passed: bool,
        latency_ms: u64,
        cost: f64,
        tokens: u64,
        detail: &str,
    ) -> Result<()> {
        core_registry::record_probe_outcome(
            &self.c(),
            probe_run_id,
            model_id,
            device_id,
            task_type,
            passed,
            latency_ms,
            cost,
            tokens,
            detail,
        )
    }

    /// The (model, task type) of a recorded outcome; an error says why there's none.
    fn outcome_key(&self, thread_id: &str) -> Result<(String, String)> {
        let key = core_registry::outcome_key(&self.c(), thread_id)?;
        match (key, self.thread(thread_id)) {
            (Some(k), _) => Ok(k),
            (None, Some(t)) if t.status == "running" => {
                bail!("thread {thread_id} is still running; rate it once its result is in")
            }
            (None, Some(_)) => bail!("thread {thread_id} has no recorded outcome"),
            (None, None) => bail!("no thread {thread_id}"),
        }
    }

    /// The orchestrator's 1–5 grade for a finished thread's result.
    pub fn grade_thread(&self, thread_id: &str, grade: i64, note: &str) -> Result<()> {
        core_registry::validate_grade(grade)?;
        let (model_id, task_type) = self.outcome_key(thread_id)?;
        let model = self.models().into_iter().find(|m| m.id == model_id);
        core_registry::grade_outcome(&self.c(), thread_id, grade, note, model.as_ref(), &task_type)
    }

    /// Your thumbs up (1), down (-1), or neither (`None`) for a finished thread.
    pub fn rate_thread(&self, thread_id: &str, rating: Option<i64>) -> Result<()> {
        let (model_id, task_type) = self.outcome_key(thread_id)?;
        let model = self.models().into_iter().find(|m| m.id == model_id);
        core_registry::rate_outcome(&self.c(), thread_id, rating, model.as_ref(), &task_type)
    }

    /// Stats per model or device for real thread outcomes: one row per task type, plus
    /// (unless `task_type` is given) one row with an empty task type for everything together.
    pub fn outcome_stats(&self, by: By, subject: Option<&str>, task_type: Option<&str>) -> Vec<OutcomeStats> {
        core_registry::outcome_stats(&self.c(), by, subject, task_type)
    }

    /// Stats per model for deterministic probe runs (`source = 'probe'`).
    pub fn probe_stats(&self, model_id: Option<&str>, task_type: Option<&str>) -> Vec<OutcomeStats> {
        core_registry::probe_stats(&self.c(), model_id, task_type)
    }

    /// Stats per model or device filtered by outcome `source` (`thread` or `probe`).
    pub fn outcome_stats_by_source(
        &self,
        by: By,
        subject: Option<&str>,
        task_type: Option<&str>,
        source: &str,
    ) -> Vec<OutcomeStats> {
        core_registry::outcome_stats_by_source(&self.c(), by, subject, task_type, source)
    }

    pub fn registry_stats(&self) -> RegistryStats {
        core_registry::registry_stats(&self.c())
    }

    // ---- use-case proposals

    pub fn proposals(&self, status: Option<&str>) -> Vec<RegistryProposal> {
        core_registry::proposals(&self.c(), status)
    }

    pub fn proposal(&self, id: i64) -> Option<RegistryProposal> {
        core_registry::proposal(&self.c(), id)
    }

    /// Propose new use-case text for a model. One pending proposal per model.
    pub fn propose_use_cases(&self, model_id: &str, text: &str, reason: &str, source: &str) -> Result<RegistryProposal> {
        let Some(model) = self.models().into_iter().find(|m| m.id == model_id) else {
            bail!("no model {model_id:?}")
        };
        core_registry::propose_use_cases(&self.c(), &model, text, reason, source)
    }

    /// Create or update a pending use-case proposal from a probe run.
    pub fn upsert_probe_proposal(
        &self,
        model_id: &str,
        probe_summary: &str,
        probe_reason: &str,
    ) -> Result<Option<RegistryProposal>> {
        let Some(model) = self.models().into_iter().find(|m| m.id == model_id) else {
            bail!("no model {model_id:?}")
        };
        core_registry::upsert_probe_proposal(&self.c(), &model, probe_summary, probe_reason)
    }

    /// Accept (the model's use cases become the proposed text) or reject a pending proposal.
    pub fn decide_proposal(&self, id: i64, accept: bool) -> Result<RegistryProposal> {
        let mut c = self.c();
        core_registry::decide_proposal(&mut c, id, accept)
    }

    /// Automatic check after an outcome.
    pub fn check_use_cases(&self, model_id: &str, task_type: &str) -> Option<RegistryProposal> {
        let model = self.models().into_iter().find(|m| m.id == model_id)?;
        core_registry::check_use_cases(&self.c(), &model, task_type)
    }

    // ---- priority rules

    pub fn add_rule(&self, text: &str, rule: &RuleSpec) -> Result<PriorityRule> {
        core_registry::add_rule(&self.c(), text, rule)
    }

    /// Every rule, enabled or not, oldest first.
    pub fn rules(&self) -> Vec<PriorityRule> {
        core_registry::rules(&self.c())
    }

    /// Returns false if there's no such rule.
    pub fn set_rule_enabled(&self, id: i64, enabled: bool) -> Result<bool> {
        core_registry::set_rule_enabled(&self.c(), id, enabled)
    }

    pub fn delete_rule(&self, id: i64) -> Result<bool> {
        core_registry::delete_rule(&self.c(), id)
    }

    // ---- routing

    /// Provider id → base_url (without decrypting keys).
    fn provider_urls(&self) -> HashMap<String, Option<String>> {
        let c = self.c();
        let mut st = c.prepare("SELECT id, base_url FROM providers").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().filter_map(Result::ok).collect()
    }

    /// Provider ids configured to run through a device.
    fn device_providers(&self) -> HashSet<String> {
        self.providers()
            .unwrap_or_default()
            .into_iter()
            .filter(|provider| provider.via_device().is_some())
            .map(|provider| provider.id)
            .collect()
    }

    /// Whether a model counts as local: flagged, hosted on a device, or its provider's URL is local.
    pub fn model_is_local(&self, m: &ModelEntry) -> bool {
        let urls = self.provider_urls();
        let device_providers = self.device_providers();
        core_registry::model_is_local(
            m,
            urls.get(&m.provider_id).and_then(|u| u.as_deref()),
            device_providers.contains(&m.provider_id),
        )
    }

    /// Choose the model for a thread, or check the one the orchestrator named against
    /// the rules. Errors are meant for the orchestrator to relay.
    pub fn route_model(&self, requested: Option<&str>, task_type: Option<&str>, tags: &[String]) -> Result<Route, String> {
        self.route_model_with(requested, task_type, tags, false)
    }

    /// [`Db::route_model`], with `prefer_cheaper` (the thread has a budget, `limits.rs`):
    /// among models the rules and records leave equal, the cheaper one wins.
    pub fn route_model_with(
        &self,
        requested: Option<&str>,
        task_type: Option<&str>,
        tags: &[String],
        prefer_cheaper: bool,
    ) -> Result<Route, String> {
        self.route_model_available(requested, task_type, tags, prefer_cheaper, &HashSet::new())
    }

    /// Route while excluding unavailable providers from automatic selection.
    /// An explicitly requested model is still returned so the caller can surface
    /// its precise availability error instead of silently substituting a model.
    pub fn route_model_available(
        &self,
        requested: Option<&str>,
        task_type: Option<&str>,
        tags: &[String],
        prefer_cheaper: bool,
        unavailable_providers: &HashSet<String>,
    ) -> Result<Route, String> {
        let models = self.models();
        let urls = self.provider_urls();
        let device_providers = self.device_providers();
        let local = core_registry::local_map(&models, &urls, &device_providers);
        core_registry::route_model(
            &self.c(),
            &models,
            &local,
            requested,
            task_type,
            tags,
            prefer_cheaper,
            unavailable_providers,
        )
    }
}

/// What `list_models` shows the orchestrator: each model with its effective
/// `local` flag, stats per task type, brief probe summary and any pending proposal,
/// plus the enabled rules.
pub fn models_overview(db: &Db) -> Value {
    let models = db.models();
    let urls = db.provider_urls();
    let device_providers = db.device_providers();
    let local = core_registry::local_map(&models, &urls, &device_providers);
    core_registry::models_overview(&db.c(), &models, &local)
}

// ---- orchestrator tools

pub fn registry_tools(hub: &Arc<Hub>, conversation_id: &str) -> Vec<Arc<dyn Tool>> {
    let ctx = || RegCtx { hub: hub.clone(), conversation_id: conversation_id.to_string() };
    vec![Arc::new(GradeThread(ctx())), Arc::new(ProposeUseCases(ctx()))]
}

struct RegCtx {
    hub: Arc<Hub>,
    conversation_id: String,
}

fn str_arg<'a>(input: &'a Value, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or_default()
}

struct GradeThread(RegCtx);
#[async_trait]
impl Tool for GradeThread {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "grade_thread".into(),
            description: "Grade a finished thread's result from 1 (useless) to 5 (excellent), with a short note. \
                          Grades feed the model registry's stats, which choose models for future threads."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "thread_id": {"type": "string"},
                "grade": {"type": "integer", "minimum": 1, "maximum": 5},
                "note": {"type": "string", "description": "Why, in a few words"}
            }, "required": ["thread_id", "grade"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let id = str_arg(&input, "thread_id");
        if !self.0.hub.db.thread(id).is_some_and(|t| t.conversation_id == self.0.conversation_id) {
            return ToolOutput::err("no such thread in this conversation");
        }
        let grade = input.get("grade").and_then(|g| g.as_i64().or_else(|| g.as_str()?.trim().parse().ok()));
        let Some(grade) = grade else { return ToolOutput::err("grade must be a number from 1 to 5") };
        match self.0.hub.db.grade_thread(id, grade, str_arg(&input, "note")) {
            Ok(()) => ToolOutput::ok(json!({"graded": id, "grade": grade}).to_string()),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

struct ProposeUseCases(RegCtx);
#[async_trait]
impl Tool for ProposeUseCases {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "propose_use_cases".into(),
            description: "Propose new use-case text for a model when its stats clearly contradict what the registry \
                          says it's for. The user approves or rejects it; nothing changes until then."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "model_id": {"type": "string"},
                "text": {"type": "string", "description": "The full new use cases, e.g. \"Long refactors, architecture review\""},
                "reason": {"type": "string", "description": "The evidence, e.g. \"9 of 10 code threads succeeded\""}
            }, "required": ["model_id", "text", "reason"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let db = &self.0.hub.db;
        match db.propose_use_cases(str_arg(&input, "model_id"), str_arg(&input, "text"), str_arg(&input, "reason"), "orchestrator") {
            Ok(p) => ToolOutput::ok(
                json!({"proposed": p.id, "note": "Waiting for the user (grouper models proposals)."}).to_string(),
            ),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

// ---- HTTP API (merged into the hub's router)

/// A response refusing the request unless it has a valid token.
pub(crate) fn deny_unless_authed(hub: &Hub, headers: &HeaderMap) -> Option<Response> {
    hub.auth(headers).is_none().then(|| err(StatusCode::UNAUTHORIZED, "invalid or missing device token"))
}

/// A response refusing the request unless it has an admin token, as every change
/// to the registry needs.
pub(crate) fn deny_unless_admin(hub: &Hub, headers: &HeaderMap) -> Option<Response> {
    match hub.auth(headers) {
        None => Some(err(StatusCode::UNAUTHORIZED, "invalid or missing device token")),
        Some(a) if !a.admin => Some(err(StatusCode::FORBIDDEN, "this needs an admin token (grouper-hub device add --admin)")),
        Some(_) => None,
    }
}

pub(crate) fn routes() -> Router<Arc<Hub>> {
    Router::new()
        .route("/v1/threads/{id}/rating", post(rate))
        .route("/v1/registry/stats", get(stats))
        .route("/v1/registry/proposals", get(list_proposals))
        .route("/v1/registry/proposals/{id}", post(decide))
        .route("/v1/registry/rules", get(list_rules).post(add_rule))
        .route("/v1/registry/rules/{id}", post(set_rule).delete(delete_rule))
}

#[derive(Deserialize)]
struct RatingBody {
    /// `up`, `down` or `clear`.
    rating: String,
}

async fn rate(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<String>, Json(b): Json<RatingBody>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let rating = match core_registry::norm(&b.rating).as_str() {
        "up" | "+1" | "1" => Some(1),
        "down" | "-1" => Some(-1),
        "clear" | "none" | "0" => None,
        _ => return err(StatusCode::BAD_REQUEST, "rating must be up, down or clear"),
    };
    if hub.db.thread(&id).is_none() {
        return err(StatusCode::NOT_FOUND, format!("no thread {id}"));
    }
    match hub.db.rate_thread(&id, rating) {
        Ok(()) => Json(json!({"thread_id": id, "rating": rating})).into_response(),
        Err(e) => err(StatusCode::CONFLICT, e),
    }
}

async fn stats(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if let Some(r) = deny_unless_authed(&hub, &headers) {
        return r;
    }
    Json(hub.db.registry_stats()).into_response()
}

#[derive(Deserialize)]
struct ProposalQuery {
    /// `pending`, `accepted`, `rejected` or `all` (default `pending`).
    status: Option<String>,
}

async fn list_proposals(State(hub): State<Arc<Hub>>, headers: HeaderMap, Query(q): Query<ProposalQuery>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let status = q.status.unwrap_or_else(|| "pending".into());
    Json(hub.db.proposals((status != "all").then_some(status.as_str()))).into_response()
}

#[derive(Deserialize)]
struct Decision {
    accept: bool,
}

async fn decide(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<i64>, Json(d): Json<Decision>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    match hub.db.decide_proposal(id, d.accept) {
        Ok(p) => Json(p).into_response(),
        Err(e) => err(StatusCode::CONFLICT, e),
    }
}

async fn list_rules(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    Json(hub.db.rules()).into_response()
}

async fn add_rule(State(hub): State<Arc<Hub>>, headers: HeaderMap, Json(b): Json<RuleInput>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    match hub.db.add_rule(&b.text, &b.rule) {
        Ok(r) => Json(r).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
struct Enabled {
    enabled: bool,
}

async fn set_rule(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<Enabled>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    match hub.db.set_rule_enabled(id, b.enabled) {
        Ok(true) => Json(json!({"id": id, "enabled": b.enabled})).into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, format!("no rule #{id}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn delete_rule(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    match hub.db.delete_rule(id) {
        Ok(true) => Json(json!({"deleted": id})).into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, format!("no rule #{id}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

