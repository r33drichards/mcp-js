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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::artifacts::ArtifactContent;
    use serde_json::Value;
    use std::sync::Arc as StdArc;

    fn schema() -> StdArc<rmcp::model::JsonObject> {
        StdArc::new(
            json!({"type": "object", "properties": {"x": {"type": "number"}}})
                .as_object()
                .cloned()
                .unwrap(),
        )
    }

    #[test]
    fn legacy_tool_preserves_name_description_and_schema() {
        let tool = rmcp::model::Tool::new("run_js", "Run JavaScript", schema());
        let legacy = to_legacy_tool(&tool);
        assert_eq!(legacy.name.as_ref(), "run_js");
        assert_eq!(legacy.description.as_deref(), Some("Run JavaScript"));
        assert_eq!(
            serde_json::to_value(&*legacy.input_schema).unwrap(),
            json!({"type": "object", "properties": {"x": {"type": "number"}}})
        );
        assert!(legacy.annotations.is_none());
    }

    #[test]
    fn legacy_tool_without_description_stays_none() {
        let tool = rmcp::model::Tool::new_with_raw("ping", None, schema());
        let legacy = to_legacy_tool(&tool);
        assert_eq!(legacy.name.as_ref(), "ping");
        assert!(legacy.description.is_none());
    }

    #[test]
    fn artifact_blocks_map_each_variant_to_its_content_type() {
        let image = serde_json::to_value(artifact_block(ArtifactContent::Image {
            data_base64: "aW1n".into(),
            mime_type: "image/png".into(),
        }))
        .unwrap();
        assert_eq!(image["type"], "image");
        assert_eq!(image["data"], "aW1n");
        assert_eq!(image["mimeType"], "image/png");

        let audio = serde_json::to_value(artifact_block(ArtifactContent::Audio {
            data_base64: "YXVk".into(),
            mime_type: "audio/wav".into(),
        }))
        .unwrap();
        assert_eq!(audio["type"], "audio");
        assert_eq!(audio["data"], "YXVk");
        assert_eq!(audio["mimeType"], "audio/wav");

        let text =
            serde_json::to_value(artifact_block(ArtifactContent::Text("hello".into()))).unwrap();
        assert_eq!(text["type"], "text");
        assert_eq!(text["text"], "hello");

        // Binary payloads that are neither image nor audio ride as base64 text.
        let base64 =
            serde_json::to_value(artifact_block(ArtifactContent::Base64("AAEC".into()))).unwrap();
        assert_eq!(base64["type"], "text");
        assert_eq!(base64["text"], "AAEC");
    }

    #[test]
    fn ok_result_puts_json_first_then_artifacts() {
        let response = crate::mcp_dispatch::ToolResponse {
            json: json!({"result": 42}),
            artifacts: vec![
                ArtifactContent::Text("note".into()),
                ArtifactContent::Image {
                    data_base64: "aW1n".into(),
                    mime_type: "image/png".into(),
                },
            ],
        };
        let value = serde_json::to_value(ok_result(response)).unwrap();
        assert_ne!(value["isError"], json!(true));
        let content = value["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        // The JSON payload is carried as a text block containing the JSON.
        assert_eq!(content[0]["type"], "text");
        let payload: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload, json!({"result": 42}));
        assert_eq!(content[1]["text"], "note");
        assert_eq!(content[2]["type"], "image");
    }

    #[test]
    fn ok_result_without_artifacts_has_only_the_json_block() {
        let value = serde_json::to_value(ok_result(json!({"ok": true}).into())).unwrap();
        let content = value["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        let payload: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload, json!({"ok": true}));
    }

    #[test]
    fn doc_resources_list_the_four_docs_with_sizes_for_static_files() {
        let resources = doc_resources();
        let uris: Vec<&str> = resources.iter().map(|r| r.uri.as_str()).collect();
        assert_eq!(
            uris,
            [
                "docs://readme",
                "docs://llms-txt",
                "docs://openapi",
                "docs://tools"
            ]
        );
        let by_uri = |uri: &str| resources.iter().find(|r| r.uri == uri).unwrap();
        assert_eq!(by_uri("docs://readme").name, "README");
        assert_eq!(
            by_uri("docs://readme").mime_type.as_deref(),
            Some("text/markdown")
        );
        assert_eq!(by_uri("docs://readme").size, Some(README_MD.len() as u32));
        assert_eq!(by_uri("docs://llms-txt").size, Some(LLMS_TXT.len() as u32));
        // Generated docs have no fixed size to advertise.
        assert_eq!(by_uri("docs://openapi").size, None);
        assert_eq!(
            by_uri("docs://openapi").mime_type.as_deref(),
            Some("application/json")
        );
        assert_eq!(by_uri("docs://tools").size, None);
        for resource in &resources {
            assert!(
                resource
                    .description
                    .as_deref()
                    .is_some_and(|d| !d.is_empty())
            );
        }
    }

    fn read_text(uri: &str, heap: bool, fs: bool) -> (String, String) {
        let result = read_doc_resource(uri, heap, fs).expect("known doc URI");
        assert_eq!(result.contents.len(), 1);
        match &result.contents[0] {
            ResourceContents::TextResourceContents {
                uri: got_uri,
                mime_type,
                text,
            } => {
                assert_eq!(got_uri, uri);
                (text.clone(), mime_type.clone().unwrap())
            }
            other => panic!("expected text contents, got {other:?}"),
        }
    }

    #[test]
    fn read_doc_resource_serves_readme_and_llms_txt_verbatim() {
        let (text, mime) = read_text("docs://readme", false, false);
        assert_eq!(text, README_MD);
        assert_eq!(mime, "text/markdown");

        let (text, mime) = read_text("docs://llms-txt", true, true);
        assert_eq!(text, LLMS_TXT);
        assert_eq!(mime, "text/markdown");
    }

    #[test]
    fn read_doc_resource_serves_parseable_openapi_json() {
        let (text, mime) = read_text("docs://openapi", false, false);
        assert_eq!(mime, "application/json");
        let spec: Value = serde_json::from_str(&text).unwrap();
        assert!(
            spec["openapi"]
                .as_str()
                .is_some_and(|v| v.starts_with("3."))
        );
        assert!(spec["paths"].is_object());
    }

    #[test]
    fn read_doc_resource_tools_catalog_reflects_heap_and_fs_mode() {
        let (text, mime) = read_text("docs://tools", true, true);
        assert_eq!(mime, "application/json");
        let catalog: Value = serde_json::from_str(&text).unwrap();
        let names: Vec<&str> = catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"run_js"), "tools: {names:?}");

        // The catalog is mode-aware: heap/fs change what it advertises.
        let (stateless, _) = read_text("docs://tools", false, false);
        assert_ne!(text, stateless);
    }

    #[test]
    fn read_doc_resource_rejects_unknown_uris() {
        assert!(read_doc_resource("docs://nope", true, true).is_none());
        assert!(read_doc_resource("", false, false).is_none());
        assert!(read_doc_resource("file:///etc/passwd", false, false).is_none());
    }
}
