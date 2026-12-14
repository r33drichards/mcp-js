//! A trusted host binds a sandboxed view to one of these static, authenticated
//! HTTP endpoints. A callback supplies only the original name or URI. Nothing
//! in its parameters can select another source or the aggregate dispatcher.
pub(crate) mod bridge;
use super::*;
use crate::engine::{Engine, mcp_client::AuthorizedCall};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use std::{borrow::Cow, collections::HashSet, sync::Arc};

const EXT: &str = "io.modelcontextprotocol/ui";
const MIME: &str = "text/html;profile=mcp-app";

pub(crate) fn client_capabilities() -> ClientCapabilities {
    let mut caps = ClientCapabilities::default();
    let mut settings = JsonObject::new();
    settings.insert("mimeTypes".into(), json!([MIME]));
    caps.extensions
        .get_or_insert_default()
        .insert(EXT.to_owned(), settings);
    caps
}

pub(super) fn request_meta(route: &Route<'_>) -> Option<RequestMetaObject> {
    (!route.source.info.protocol_version.has_initialize()).then(|| {
        let mut meta = RequestMetaObject::new();
        meta.set_client_capabilities(client_capabilities());
        meta
    })
}

fn supports_ui(caps: &ClientCapabilities) -> bool {
    caps.extensions
        .as_ref()
        .and_then(|e| e.get(EXT))
        .and_then(|settings| settings.get("mimeTypes"))
        .and_then(Value::as_array)
        .is_some_and(|types| types.iter().any(|t| t == MIME))
}

pub(super) fn descriptor(tool: &Tool) -> Option<Tool> {
    normalized(tool, "app")
}

fn normalized(tool: &Tool, audience: &str) -> Option<Tool> {
    if tool.name.is_empty()
        || tool.name.len() > 128
        || !tool
            .name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return None;
    }
    tools::valid_tool(tool)?;
    let mut result = tool.clone();
    let Some(meta) = &tool.meta else {
        return Some(result);
    };
    let mut ui = match meta.get("ui") {
        Some(ui) => ui.as_object()?.clone(),
        None => JsonObject::new(),
    };
    if let Some(visibility) = ui.get("visibility") {
        let allowed = visibility.as_array()?;
        if !allowed.iter().any(|v| v == audience)
            || allowed.iter().any(|v| v != "app" && v != "model")
        {
            return None;
        }
    }
    if let Some(flat) = meta.get("ui/resourceUri") {
        if ui.get("resourceUri").is_some_and(|v| v != flat) {
            return None;
        }
        ui.insert("resourceUri".into(), flat.clone());
    }
    if let Some(uri) = ui.get("resourceUri") {
        let uri = uri.as_str()?;
        if uri.strip_prefix("ui://")?.is_empty() || iri_string::types::IriStr::new(uri).is_err() {
            return None;
        }
    }
    ui.retain(|key, _| matches!(key.as_str(), "resourceUri" | "visibility"));
    routing::filter_meta(&mut result.meta);
    if !ui.is_empty() {
        result
            .meta
            .get_or_insert_default()
            .insert("ui".into(), Value::Object(ui));
    }
    Some(result)
}

/// Mount only behind the same bearer authentication and Host/Origin guards
/// as the main listener. No wildcard path or callback-supplied source header.
pub fn app_router(runtime: Arc<Engine>, hosts: &[String], origins: &[String]) -> axum::Router {
    let mut routes = axum::Router::new();
    let Some(manager) = runtime.mcp_client_manager() else {
        return routes;
    };
    for alias in manager
        .proxy()
        .servers()
        .filter(|a| manager.proxy().enabled(a, "apps"))
    {
        let service = AppService {
            runtime: runtime.clone(),
            alias: alias.to_owned(),
        };
        let transport = StreamableHttpService::new(
            move || Ok(service.clone()),
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default()
                .with_allowed_hosts(hosts.to_vec())
                .with_allowed_origins(origins.to_vec())
                .with_legacy_session_mode(false)
                .with_stateless_protocol_metadata_required(true),
        );
        routes = routes.route_service(&format!("/mcp/apps/{alias}"), transport);
    }
    routes
}

#[derive(Clone)]
struct AppService {
    runtime: Arc<Engine>,
    alias: String,
}

impl AppService {
    fn router<'a>(
        &self,
        manager: &'a McpClientManager,
        context: &'a RequestContext<RoleServer>,
    ) -> Result<Router<'a>, ErrorData> {
        let mut router = Router::native(manager, context);
        if !router.modern
            || router.caller.subject.is_none()
            || !context
                .client_capabilities()
                .as_ref()
                .is_some_and(supports_ui)
            || self.runtime.mcp_tools_hooks.is_none()
        {
            return Err(denied());
        }
        router.caller.app_source = Some(self.alias.clone());
        // Interactive protocols are not negotiated on a view callback.
        router.context = None;
        Ok(router)
    }

    async fn visible(runtime: &Engine, route: &Route<'_>) -> Result<Vec<Tool>, ErrorData> {
        bridge::check(route, "tools/list", None, None).await?;
        let mut tools = Vec::new();
        let mut seen = HashSet::new();
        let duplicates: HashSet<_> = route
            .source
            .tools
            .iter()
            .filter_map(|t| (!seen.insert(&t.name)).then_some(&t.name))
            .collect();
        for tool in route.source.tools.iter() {
            if duplicates.contains(&tool.name) {
                continue;
            }
            let app = route.router.caller.app_source.is_some();
            if !app && tools::publish(runtime, route.router.manager, route.alias, tool).is_none() {
                continue;
            }
            let Some(tool) = normalized(tool, if app { "app" } else { "model" }) else {
                continue;
            };
            if bridge::check(route, "tools/list", Some(&tool.name), None)
                .await
                .is_err()
            {
                continue;
            }
            if let Some(uri) = view_uri(&tool)
                && (bridge::check(route, "resources/read", Some(uri), None)
                    .await
                    .is_err()
                    || bridge::check(route, "tools/call", Some(&tool.name), None)
                        .await
                        .is_err()
                    || !permits_preload(runtime, route.alias, &tool.name).await)
            {
                continue;
            }
            tools.push(tool);
        }
        bounded(&tools, MAX_RESPONSE_BYTES)?;
        Ok(tools)
    }
}

// A page can be requested before invocation, with no tool arguments.
// Check the same pre-dispatch chain without executing the tool. A rewrite
// cannot authorize a different tool's page or invent an argument grant.
async fn permits_preload(runtime: &Engine, alias: &str, name: &str) -> bool {
    let Some(hooks) = runtime.mcp_tools_hooks.clone() else {
        return false;
    };
    AuthorizedCall::prepare(hooks, alias, name, None)
        .await
        .is_ok_and(|grant| {
            grant.request.server == alias
                && grant.request.tool == name
                && grant.request.arguments.is_none()
        })
}

fn view_uri(tool: &Tool) -> Option<&str> {
    tool.meta.as_ref()?.get("ui")?.get("resourceUri")?.as_str()
}

async fn allow_view(runtime: &Engine, route: &Route<'_>, uri: &str) -> Result<(), ErrorData> {
    if AppService::visible(runtime, route)
        .await?
        .iter()
        .any(|tool| view_uri(tool) == Some(uri))
    {
        Ok(())
    } else {
        Err(denied())
    }
}

// Renderable documents must carry precise sandbox settings. Reject invalid
// fields rather than stripping a requested restriction and widening access.
fn sandbox(ui: &Value) -> bool {
    fn origin(value: &Value, connect: bool) -> bool {
        value
            .as_str()
            .and_then(|raw| url::Url::parse(raw).ok())
            .is_some_and(|url| {
                (url.scheme() == "https" || (connect && url.scheme() == "wss"))
                    && url.host_str().is_some_and(|host| !host.contains('*'))
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
    }
    ui.as_object().is_some_and(|settings| {
        settings.iter().all(|(key, value)| match key.as_str() {
            "domain" => origin(value, false),
            "prefersBorder" => value.is_boolean(),
            "csp" => value.as_object().is_some_and(|rules| {
                rules.iter().all(|(key, list)| {
                    matches!(
                        key.as_str(),
                        "connectDomains" | "resourceDomains" | "frameDomains" | "baseUriDomains"
                    ) && list.as_array().is_some_and(|entries| {
                        entries
                            .iter()
                            .all(|uri| origin(uri, key == "connectDomains"))
                    })
                })
            }),
            "permissions" => value.as_object().is_some_and(|permissions| {
                permissions.iter().all(|(key, entry)| {
                    matches!(
                        key.as_str(),
                        "camera" | "microphone" | "geolocation" | "clipboardWrite"
                    ) && entry.as_object().is_some_and(|args| args.is_empty())
                })
            }),
            _ => false,
        })
    })
}

async fn approve_document(
    route: &Route<'_>,
    uri: &str,
    document: &mut ResourceContents,
) -> Result<(), ErrorData> {
    let ResourceContents::TextResourceContents {
        uri: actual,
        mime_type,
        meta,
        ..
    } = document
    else {
        return Err(invalid());
    };
    if actual != uri || mime_type.as_deref() != Some(MIME) {
        return Err(invalid());
    }
    // Pass approved sandbox constraints verbatim. Never drop a CSP or
    // elevate a denied permission by rewriting the document.
    let ui = meta.take().and_then(|mut m| m.remove("ui"));
    if let Some(ui) = ui {
        if !sandbox(&ui) {
            return Err(invalid());
        }
        bridge::check(route, "resources/read", Some(uri), Some(&json!({"ui":ui}))).await?;
        meta.get_or_insert_default().insert("ui".to_owned(), ui);
    }
    if route.router.caller.app_source.is_none() {
        *actual = bridge::qualified(route.alias, uri)?;
    }
    Ok(())
}

/// UI links and embedded documents require the same association and
/// permissions as a preload. All ordinary links still use the shared mapper.
pub(super) async fn blocks(
    runtime: &Engine,
    route: &Route<'_>,
    items: &mut [ContentBlock],
) -> Result<(), ErrorData> {
    let mapper = route.mapper();
    let mut allowed: Option<HashSet<String>> = None;
    for item in items {
        let uri = match &*item {
            ContentBlock::ResourceLink(link) => Some(link.uri.as_str()),
            ContentBlock::Resource(embedded) => match &embedded.resource {
                ResourceContents::TextResourceContents { uri, .. } => Some(uri.as_str()),
                _ => None,
            },
            _ => None,
        };
        let Some(uri) = uri.filter(|v| v.starts_with("ui://")) else {
            mapper.block(item).await?;
            continue;
        };
        if allowed.is_none() {
            allowed = Some(
                AppService::visible(runtime, route)
                    .await?
                    .iter()
                    .filter_map(view_uri)
                    .map(str::to_owned)
                    .collect(),
            );
        }
        if !allowed.as_ref().is_some_and(|views| views.contains(uri)) {
            return Err(denied());
        }
        let uri = uri.to_owned();
        match item {
            ContentBlock::ResourceLink(link) => {
                if link.mime_type.as_deref().is_some_and(|mime| mime != MIME) {
                    return Err(invalid());
                }
                if route.router.caller.app_source.is_none() {
                    link.uri = bridge::qualified(route.alias, &uri)?;
                }
                link.meta = None;
                link.mime_type = Some(MIME.to_owned());
            }
            ContentBlock::Resource(embedded) => {
                approve_document(route, &uri, &mut embedded.resource).await?;
                embedded.meta = None;
            }
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

impl rmcp::ServerHandler for AppService {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![ProtocolVersion::V_2026_07_28])
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        let manager = self.runtime.mcp_client_manager()?;
        tools::lookup(
            &self.runtime,
            &manager,
            &manager.source(&self.alias)?,
            &self.alias,
            name,
            true,
        )
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let manager = self.runtime.mcp_client_manager().ok_or_else(unavailable)?;
        let router = self.router(&manager, &context)?;
        let route = router.route(&self.alias, "tools/list")?;
        let tools = router.run(Self::visible(&self.runtime, &route)).await?;
        Ok(ListToolsResult::with_all_items(tools)
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let manager = self.runtime.mcp_client_manager().ok_or_else(unavailable)?;
        let router = self.router(&manager, &context)?;
        tools::invoke(&self.runtime, &router, &self.alias, &request.name, &request).await
    }

    async fn list_resources(
        &self,
        _: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let manager = self.runtime.mcp_client_manager().ok_or_else(unavailable)?;
        let router = self.router(&manager, &context)?;
        let route = router.route(&self.alias, "resources/list")?;
        router
            .run(async {
                route.check("resources/list", None, None).await?;
                let mut seen = HashSet::new();
                let mut items = Vec::new();
                for tool in Self::visible(&self.runtime, &route).await? {
                    if let Some(uri) = view_uri(&tool)
                        && seen.insert(uri.to_owned())
                        && route.check("resources/list", Some(uri), None).await.is_ok()
                    {
                        items.push(Resource::new(uri, tool.name.as_ref()).with_mime_type(MIME));
                    }
                }
                bounded(&items, MAX_RESPONSE_BYTES)?;
                Ok(ListResourcesResult::with_all_items(items)
                    .with_ttl_ms(0)
                    .with_cache_scope(CacheScope::Private))
            })
            .await
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let manager = self.runtime.mcp_client_manager().ok_or_else(unavailable)?;
        let router = self.router(&manager, &context)?;
        let route = router.route(&self.alias, "resources/read")?;
        router
            .run(read_source(&self.runtime, &route, request))
            .await
    }
}

async fn read_source(
    runtime: &Engine,
    route: &Route<'_>,
    request: ReadResourceRequestParams,
) -> Result<ReadResourceResponse, ErrorData> {
    const READ: &str = "resources/read";
    bounded(&request, MAX_REQUEST_BYTES)?;
    if request.request_state.is_some() || request.input_responses.is_some() {
        return Err(invalid());
    }
    let uri = request.uri.as_str();
    bridge::check(route, READ, Some(uri), None).await?;
    let view = uri.starts_with("ui://");
    if view {
        allow_view(runtime, route, uri).await?;
    } else {
        routing::validate_uri(uri, false)?;
    }
    let mut params = ReadResourceRequestParams::new(uri);
    params.meta = request_meta(route);
    route.approve(READ, false).await?;
    let ReadResourceResponse::Complete(mut result) = route
        .source
        .peer
        .read_resource_once(params)
        .await
        .map_err(upstream)?
    else {
        return Err(input_unsupported());
    };
    bounded(&result, MAX_RESPONSE_BYTES)?;
    if view {
        let [document] = result.contents.as_mut_slice() else {
            return Err(invalid());
        };
        approve_document(route, uri, document).await?;
    } else {
        route.mapper().contents(&mut result.contents).await?;
    }
    result.meta = None;
    result.result_type = Some(ResultType::COMPLETE);
    Ok(result
        .with_ttl_ms(0)
        .with_cache_scope(CacheScope::Private)
        .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::hooks::{HookCaps, build_hook_chain};

    #[tokio::test]
    async fn preloading_needs_tool_access_before_it_has_arguments() {
        let engine = Engine::new_stateless(8 * 1024 * 1024, 5, 1);
        assert!(!permits_preload(&engine, "east", "show").await);
        let policies = serde_json::from_value(json!({"policies":[{
            "url":r#"inline:rego:package mcp.tools
                import rego.v1
                default allow := false
                allow if {
                    input.operation == "mcp_call_tool"
                    input.arguments == null
                    input.server == "east"
                    input.tool == "show"
                }"#
        }]}))
        .unwrap();
        let hooks = build_hook_chain(
            "mcp_tools",
            &policies,
            "mcp/tools",
            "data.mcp.tools.allow",
            HookCaps {
                input_mutation: true,
                post: true,
            },
        )
        .unwrap();
        let engine = engine.with_mcp_tools_hooks(Arc::new(hooks));
        assert!(permits_preload(&engine, "east", "show").await);
        assert!(!permits_preload(&engine, "west", "show").await);
        assert!(!permits_preload(&engine, "east", "private").await);
    }

    #[test]
    fn malformed_sandbox_grants_do_not_fall_back_to_broader_permissions() {
        assert!(sandbox(&json!({
            "domain":"https://app.example.org",
            "permissions":{"camera":{}},
            "csp":{"connectDomains":["wss://api.example.org"],"frameDomains":[]},
            "prefersBorder":true
        })));
        for invalid in [
            json!({"permissions":{"camera":true}}),
            json!({"permissions":{"unknown":{}}}),
            json!({"csp":{"connectDomains":["*"]}}),
            json!({"csp":{"resourceDomains":["javascript:alert(1)"]}}),
            json!({"domain":"https://guest@example.org"}),
            json!({"domain":"https://example.org/path"}),
            json!({"prefersBorder":"off"}),
        ] {
            assert!(!sandbox(&invalid), "{invalid}");
        }
    }

    #[test]
    fn app_metadata_requires_valid_visibility_and_a_single_ui_address() {
        let mut tool = Tool::new_with_raw("view", None, JsonObject::new());
        assert!(descriptor(&tool).is_some());
        for meta in [
            json!({"ui": {"visibility": ["model"]}}),
            json!({"ui": {"visibility": []}}),
            json!({"ui": {"visibility": ["app", "other"]}}),
            json!({"ui": {"resourceUri": "https://example.org"}}),
            json!({"ui": {"resourceUri": "ui://view"}, "ui/resourceUri": "ui://other"}),
        ] {
            tool.meta = Some(serde_json::from_value(meta).unwrap());
            assert!(descriptor(&tool).is_none());
        }
        tool.meta = Some(
            serde_json::from_value(json!({
                "ui":{"visibility":["app"]}, "ui/resourceUri":"ui://view",
            }))
            .unwrap(),
        );
        let view = descriptor(&tool).unwrap();
        assert_eq!(view_uri(&view), Some("ui://view"));
        assert!(!crate::engine::mcp_client::model_visible(&view));
    }
}
