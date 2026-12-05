//! Harness orchestrator over MCP (package H5a).
//!
//! The hub serves Grouper's orchestrator tools at `/mcp/orchestrator` (streamable HTTP,
//! loopback only). A harness presents a per-chat bearer token from
//! [`crate::db::Db::mint_orchestrator_token`]. The raw token is never stored. An optional
//! `conversation_id` query must match the token's chat; a token for another chat is refused.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use core_agent::ToolOutput;
use core_protocol::tunnel::{result_from_text, tool_to_mcp};
use core_protocol::{AgentEvent, EventBody};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler};
use serde_json::Value;

use crate::server::{Hub, err};

/// Streamable HTTP service kept on [`Hub`] so MCP sessions survive across requests.
pub(crate) type OrchestratorHttp = StreamableHttpService<OrchestratorServer, LocalSessionManager>;

/// The chat an orchestrator token may act on, attached after the bearer check.
#[derive(Clone, Debug)]
struct OrchestratorChat(String);

pub(crate) struct OrchestratorServer {
    hub: Arc<Hub>,
}

fn chat_of(context: &RequestContext<RoleServer>) -> Result<String, ErrorData> {
    let parts = context.extensions.get::<axum::http::request::Parts>().ok_or_else(|| {
        ErrorData::internal_error("orchestrator request is missing its HTTP parts", None)
    })?;
    parts
        .extensions
        .get::<OrchestratorChat>()
        .map(|chat| chat.0.clone())
        .ok_or_else(|| ErrorData::internal_error("orchestrator request is missing its chat", None))
}

impl ServerHandler for OrchestratorServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("grouper-hub", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = crate::orchestrator::harness_orchestrator_tools(&self.hub, "");
        Ok(ListToolsResult::with_all_items(tools.iter().map(|tool| tool_to_mcp(&tool.def())).collect()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let conversation_id = chat_of(&context)?;
        let args = Value::Object(request.arguments.unwrap_or_default());
        let call_id = match &context.id {
            rmcp::model::NumberOrString::Number(n) => n.to_string(),
            rmcp::model::NumberOrString::String(s) => s.to_string(),
        };
        let name = request.name.into_owned();
        // The harness keeps its own session. Grouper's transcript is these events.
        self.hub.emit(
            &conversation_id,
            None,
            EventBody::ThreadActivity { event: AgentEvent::ToolCall { call_id: call_id.clone(), name: name.clone(), input: args.clone() } },
        );
        let tools = crate::orchestrator::harness_orchestrator_tools(&self.hub, &conversation_id);
        let out = match tools.iter().find(|tool| tool.def().name == name) {
            Some(tool) => tool.call(args).await,
            None => ToolOutput::err(format!("unknown tool {name}")),
        };
        self.hub.emit(
            &conversation_id,
            None,
            EventBody::ThreadActivity {
                event: AgentEvent::ToolResult { call_id, name, ok: !out.is_error, output: out.content.clone() },
            },
        );
        Ok(result_from_text(!out.is_error, out.content).into())
    }
}

pub(crate) fn routes() -> Router<Arc<Hub>> {
    Router::new().route("/mcp/orchestrator", any(orchestrator_mcp))
}

fn http_service(hub: &Arc<Hub>) -> OrchestratorHttp {
    hub.orchestrator_mcp
        .get_or_init(|| {
            let hub = hub.clone();
            StreamableHttpService::new(
                move || Ok(OrchestratorServer { hub: hub.clone() }),
                Arc::new(LocalSessionManager::default()),
                StreamableHttpServerConfig::default().with_sse_keep_alive(None),
            )
        })
        .clone()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ").filter(|token| !token.is_empty())
}

fn query_param(uri: &Uri, key: &str) -> Option<String> {
    uri.query()?.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (name == key).then(|| value.to_string())
    })
}

/// `GET`/`POST`/`DELETE /mcp/orchestrator`: streamable HTTP, loopback, per-chat token.
async fn orchestrator_mcp(State(hub): State<Arc<Hub>>, mut req: Request) -> Response {
    if !crate::session::is_loopback_request(req.headers(), req.extensions()) {
        return err(StatusCode::FORBIDDEN, "the orchestrator MCP endpoint only accepts loopback connections");
    }
    let Some(token) = bearer(req.headers()) else {
        return err(StatusCode::UNAUTHORIZED, "an orchestrator token is required");
    };
    let Some(conversation_id) = hub.db.orchestrator_conversation(token) else {
        return err(StatusCode::UNAUTHORIZED, "that orchestrator token isn't valid");
    };
    if let Some(asked) = query_param(req.uri(), "conversation_id")
        && asked != conversation_id
    {
        return err(StatusCode::FORBIDDEN, "this orchestrator token is for a different conversation");
    }
    req.extensions_mut().insert(OrchestratorChat(conversation_id));
    let mut service = http_service(&hub);
    let response = match tower_service::Service::call(&mut service, req).await {
        Ok(response) => response,
        Err(infallible) => match infallible {},
    };
    response.into_response()
}

