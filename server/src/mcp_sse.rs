//! Legacy HTTP+SSE transport handler.
//!
//! rmcp dropped the standalone HTTP+SSE server transport (GET /sse + POST
//! /message) after 0.1.x, so to keep `--sse-port` working this module is served
//! by the vendored rmcp 0.1.5 SSE server (`rmcp_legacy`). It is a hand-written
//! 0.1.5 `ServerHandler` (no tool macros — the renamed crate's macros would emit
//! `::rmcp::` paths that resolve to the primary crate) that delegates tool calls to
//! the shared, transport-agnostic `Engine`. The tool list mirrors the
//! primary handler's core surface (converted to 0.1.5 `Tool`s).
//!
//! Tasks are NOT offered here (0.1.5 predates the tasks utility); task-enabled
//! clients should use the Streamable HTTP transport (`--http-port`).
//!
//! The authenticated `--sse-proxy` adapter owns its session table and
//! converts legacy messages at the transport boundary. The default service
//! below remains independent of the proxy.

mod proxy;
pub use proxy::proxy_router;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use rmcp_legacy::{
    Error as McpError, RoleServer, ServerHandler,
    model::{
        Annotated, CallToolRequestParam, CallToolResult, Content, InitializeRequestParam,
        InitializeResult, ListResourcesResult, ListToolsResult, PaginatedRequestParam, RawResource,
        ReadResourceRequestParam, ReadResourceResult, Resource, ResourceContents,
        ServerCapabilities, ServerInfo, Tool,
    },
    service::RequestContext,
};
use serde_json::json;

use crate::engine::{Engine, McpRequestHeaders, ToolCallRequest};
use crate::session::{AuthenticatedPrincipal, SessionVerifier};

const LLMS_TXT: &str = include_str!("llms_txt.md");
const README_MD: &str = include_str!("../README.md");

#[derive(Clone)]
pub struct SseService {
    runtime: Arc<Engine>,
    verifier: Option<Arc<SessionVerifier>>,
    session_id: Arc<OnceLock<String>>,
    mcp_headers: Arc<OnceLock<McpRequestHeaders>>,
}

impl SseService {
    pub fn new(runtime: Arc<Engine>, verifier: Option<Arc<SessionVerifier>>) -> Self {
        Self {
            runtime,
            verifier,
            session_id: Arc::new(OnceLock::new()),
            mcp_headers: Arc::new(OnceLock::new()),
        }
    }
}

/// Convert a primary rmcp tool descriptor to a legacy (0.1.5) one. The
/// input schema is a plain `serde_json::Map` in both, so it transfers directly.
fn to_legacy_tool(tool: &rmcp::model::Tool) -> Tool {
    Tool {
        name: tool.name.to_string().into(),
        description: tool.description.as_ref().map(|d| d.to_string().into()),
        input_schema: tool.input_schema.clone(),
        annotations: None,
    }
}

fn ok_result(response: crate::mcp_dispatch::ToolResponse) -> CallToolResult {
    let mut contents = vec![match Content::json(response.json) {
        Ok(content) => content,
        Err(e) => Content::text(format!("Failed to serialize response: {e}")),
    }];
    contents.extend(response.artifacts.into_iter().map(artifact_block));
    CallToolResult::success(contents)
}

/// Map a rendered artifact payload to the matching legacy-rmcp content block:
/// image/* → `ImageContent`, audio/* → `AudioContent`, everything else →
/// `TextContent` (mirrors `mcp.rs::artifact_block` for the 0.1.5 model types).
fn artifact_block(artifact: crate::engine::artifacts::ArtifactContent) -> Content {
    use crate::engine::artifacts::ArtifactContent as AC;
    use rmcp_legacy::model::{RawAudioContent, RawContent};
    match artifact {
        AC::Image {
            data_base64,
            mime_type,
        } => Content::image(data_base64, mime_type),
        AC::Audio {
            data_base64,
            mime_type,
        } => Annotated::new(
            RawContent::Audio(Annotated::new(
                RawAudioContent {
                    data: data_base64,
                    mime_type,
                },
                None,
            )),
            None,
        ),
        AC::Text(text) | AC::Base64(text) => Content::text(text),
    }
}

fn doc_resources() -> Vec<Resource> {
    vec![
        Annotated::new(
            RawResource {
                uri: "docs://readme".into(),
                name: "README".into(),
                description: Some(
                    "Full mcp-v8 README with usage, CLI flags, and examples (Markdown)".into(),
                ),
                mime_type: Some("text/markdown".into()),
                size: Some(README_MD.len() as u32),
            },
            None,
        ),
        Annotated::new(
            RawResource {
                uri: "docs://llms-txt".into(),
                name: "llms.txt".into(),
                description: Some(
                    "Machine-readable agent guide: connection options, tools, REST API (Markdown)"
                        .into(),
                ),
                mime_type: Some("text/markdown".into()),
                size: Some(LLMS_TXT.len() as u32),
            },
            None,
        ),
        Annotated::new(
            RawResource {
                uri: "docs://openapi".into(),
                name: "OpenAPI spec".into(),
                description: Some(
                    "OpenAPI 3.0 JSON spec for the REST API (/api/exec, /api/executions/*, etc.)"
                        .into(),
                ),
                mime_type: Some("application/json".into()),
                size: None,
            },
            None,
        ),
        Annotated::new(
            RawResource {
                uri: "docs://tools".into(),
                name: "MCP tool list".into(),
                description: Some(
                    "JSON list of available MCP tools with descriptions, mode-aware".into(),
                ),
                mime_type: Some("application/json".into()),
                size: None,
            },
            None,
        ),
    ]
}

fn read_doc_resource(uri: &str, heap: bool, fs: bool) -> Option<ReadResourceResult> {
    use crate::api::ApiDoc;
    use utoipa::OpenApi as _;

    let text = match uri {
        "docs://readme" => (README_MD.to_string(), "text/markdown"),
        "docs://llms-txt" => (LLMS_TXT.to_string(), "text/markdown"),
        "docs://openapi" => (
            serde_json::to_string_pretty(&ApiDoc::openapi()).unwrap_or_default(),
            "application/json",
        ),
        "docs://tools" => (
            serde_json::to_string_pretty(&crate::mcp::built_in_tool_catalog(heap, fs))
                .unwrap_or_default(),
            "application/json",
        ),
        _ => return None,
    };

    Some(ReadResourceResult {
        contents: vec![ResourceContents::TextResourceContents {
            uri: uri.to_string(),
            mime_type: Some(text.1.into()),
            text: text.0,
        }],
    })
}

impl ServerHandler for SseService {
    fn get_info(&self) -> ServerInfo {
        let instructions = self.runtime.instructions_override()
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                let mode = match (self.runtime.heap_enabled(), self.runtime.fs_enabled()) {
                    (true, true) => "with per-session V8 heap persistence (globals persist across calls) and a per-session content-addressed filesystem at /work",
                    (true, false) => "with per-session V8 heap persistence (globals persist across calls)",
                    (false, true) => "with a per-session content-addressed filesystem at /work (files persist across calls; JS globals do NOT)",
                    (false, false) => "stateless (no state persists between calls)",
                };
                format!(
                    "JavaScript execution service {mode}. \
                     This is the legacy HTTP+SSE transport (no MCP tasks support — \
                     use the Streamable HTTP transport for tasks). \
                     Use resources/list and resources/read to explore docs://readme, \
                     docs://llms-txt, docs://openapi, and docs://tools before calling tools."
                )
            });
        ServerInfo {
            instructions: Some(instructions),
            capabilities: ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
            ..Default::default()
        }
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParam>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult {
            next_cursor: None,
            resources: doc_resources(),
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParam,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, McpError> {
        read_doc_resource(
            &request.uri,
            self.runtime.heap_enabled(),
            self.runtime.fs_enabled(),
        )
        .ok_or_else(|| {
            McpError::resource_not_found(format!("Unknown resource URI: {}", request.uri), None)
        })
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools = self
            .runtime
            .core_mcp_tools()
            .iter()
            .map(to_legacy_tool)
            .collect();
        Ok(ListToolsResult {
            next_cursor: None,
            tools,
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParam,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let name = request.name.as_ref();
        let args = request
            .arguments
            .map(serde_json::Value::Object)
            .unwrap_or_else(|| json!({}));
        let request = ToolCallRequest {
            name: name.to_string(),
            arguments_json: args.to_string(),
            session_id: self.session_id.get().cloned(),
            mcp_headers: self.mcp_headers.get().cloned(),
            host_tools: None,
        };

        // Keep legacy SSE behavior aligned with the primary MCP transports.
        let result = self
            .runtime
            .invoke_tool_response(request)
            .await
            .unwrap_or_else(|error| json!({ "error": error.to_string() }).into());
        let failed = crate::http_functions::is_management_tool(name)
            && result.json.get("error").is_some();
        let mut result = ok_result(result);
        if failed {
            result.is_error = Some(true);
        }
        Ok(result)
    }

    async fn initialize(
        &self,
        _request: InitializeRequestParam,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        if let Some(http_request_part) = context.extensions.get::<axum::http::request::Parts>() {
            let headers = &http_request_part.headers;

            if self.verifier.is_some() {
                match http_request_part.extensions.get::<AuthenticatedPrincipal>() {
                    Some(principal) => tracing::info!(
                        issuer = principal.issuer(),
                        "authenticated JWT principal propagated to SSE handler"
                    ),
                    None => tracing::warn!("authenticated JWT principal missing from SSE request"),
                }
            }

            let mut map = HashMap::new();
            for (name, value) in headers.iter() {
                if let Some(key) = name.as_str().strip_prefix("x-mcp-") {
                    if let Ok(v) = value.to_str() {
                        map.insert(key.to_string(), v.to_string());
                    }
                }
            }
            if let Some(sid) = map.get("session-id") {
                let _ = self.session_id.set(sid.clone());
            }
            if !map.is_empty() {
                let _ = self.mcp_headers.set(McpRequestHeaders { values: map });
            }
        }
        Ok(self.get_info())
    }
}
