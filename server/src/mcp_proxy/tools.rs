//! Opt-in, executable tool names. The legacy instructional stubs keep a
//! disjoint namespace and never enter this dispatcher.

use super::*;
use crate::engine::{
    Engine,
    mcp_client::{AuthorizedCall, DEFAULT_STUB_PREFIX, model_visible, transport_failed},
};
use std::{collections::HashSet, sync::Arc};

const METHOD: &str = "tools/call";

fn qualified(alias: &str, name: &str, prefixes: &[&str]) -> Option<String> {
    if name.is_empty()
        || alias.len() + 2 + name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return None;
    }
    let qualified = format!("{alias}__{name}");
    if prefixes.iter().any(|prefix| qualified.starts_with(prefix))
        || crate::http_functions::is_management_tool(&qualified)
    {
        return None;
    }
    Some(qualified)
}

// A schema from a remote source must not resolve a URL or open a local file.
// Keep this restriction even if another crate enables the default features.
pub(super) struct NoExternal;
impl jsonschema::Retrieve for NoExternal {
    fn retrieve(
        &self,
        _: &jsonschema::Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("External schema references disabled".into())
    }
}

fn validator(schema: &JsonObject) -> Option<jsonschema::Validator> {
    jsonschema::options()
        .with_retriever(NoExternal)
        .build(&Value::Object(schema.clone()))
        .ok()
}

pub(super) fn valid_tool(tool: &Tool) -> Option<()> {
    bounded(tool, MAX_RESPONSE_BYTES).ok()?;
    validator(&tool.input_schema)?;
    if let Some(output) = &tool.output_schema {
        validator(output)?;
    }
    Some(())
}

pub(super) fn publish(
    runtime: &Engine,
    manager: &McpClientManager,
    alias: &str,
    tool: &Tool,
) -> Option<Tool> {
    let name = qualified(
        alias,
        &tool.name,
        &[
            DEFAULT_STUB_PREFIX,
            &manager.stub_config().prefix,
            &runtime.wasm_stub_config.prefix,
        ],
    )?;
    if !model_visible(tool) {
        return None;
    }
    valid_tool(tool)?;
    let mut result = tool.clone();
    result.name = name.into();
    routing::filter_meta(&mut result.meta);
    Some(result)
}

pub(super) fn lookup(
    runtime: &Engine,
    manager: &McpClientManager,
    source: &ProxySource,
    alias: &str,
    name: &str,
    app: bool,
) -> Option<Tool> {
    if !supports(manager, alias, &source.info, METHOD) || runtime.mcp_tools_hooks.is_none() {
        return None;
    }
    let mut matching = source.tools.iter().filter(|t| t.name == name);
    let tool = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    if app {
        apps::descriptor(tool)
    } else {
        publish(runtime, manager, alias, tool)
    }
}

/// The SDK consults this synchronous lookup for HTTP schema validation.
/// Actual disclosure and invocation are both checked with the live caller.
pub(crate) fn get(runtime: &Engine, name: &str) -> Option<Tool> {
    if let Some(tool) = runtime.mcp_tools().into_iter().find(|t| t.name == name) {
        return Some(tool);
    }
    let (alias, original) = name.split_once("__")?;
    let manager = runtime.mcp_client_manager()?;
    let source = manager.source(alias)?;
    lookup(runtime, &manager, &source, alias, original, false)
}

pub(crate) async fn list(
    runtime: &Engine,
    context: &RequestContext<RoleServer>,
) -> Result<ListToolsResult, ErrorData> {
    let mut tools = runtime.mcp_tools();
    let Some(manager) = runtime.mcp_client_manager().filter(|m| {
        runtime.mcp_tools_hooks.is_some()
            && m.proxy()
                .servers()
                .any(|a| m.proxy().enabled(a, "direct_tools"))
    }) else {
        return Ok(ListToolsResult::with_all_items(tools));
    };
    let router = Router::native(&manager, context);
    router
        .run(async {
            let mut names: HashSet<_> = tools.iter().map(|t| t.name.clone()).collect();
            for alias in manager.proxy().servers() {
                let Ok(route) = router.route(alias, "tools/list") else {
                    continue;
                };
                if route.check("tools/list", None, None).await.is_err() {
                    continue;
                }
                let mut ui = apps::bridge::metadata(runtime, &route).await;
                let mut seen = HashSet::new();
                let duplicates: HashSet<_> = route
                    .source
                    .tools
                    .iter()
                    .filter_map(|t| (!seen.insert(&t.name)).then_some(&t.name))
                    .collect();
                for tool in route.source.tools.iter() {
                    if duplicates.contains(&tool.name)
                        || route
                            .check("tools/list", Some(&tool.name), None)
                            .await
                            .is_err()
                    {
                        continue;
                    }
                    if let Some(mut exposed) = publish(runtime, &manager, alias, tool)
                        && names.insert(exposed.name.clone())
                    {
                        if let Some(metadata) = ui.remove(tool.name.as_ref()) {
                            exposed
                                .meta
                                .get_or_insert_default()
                                .insert("ui".into(), metadata);
                        }
                        tools.push(exposed);
                    }
                }
            }
            bounded(&tools, MAX_RESPONSE_BYTES)?;
            Ok(ListToolsResult::with_all_items(tools)
                .with_ttl_ms(0)
                .with_cache_scope(CacheScope::Private))
        })
        .await
}

pub(super) async fn prepare(
    runtime: &Engine,
    route: &Route<'_>,
    name: &str,
    arguments: Option<JsonObject>,
) -> Result<AuthorizedCall, ErrorData> {
    let hooks = runtime.mcp_tools_hooks.clone().ok_or_else(denied)?;
    let tool = lookup(
        runtime,
        route.router.manager,
        &route.source,
        route.alias,
        name,
        route.router.caller.app_source.is_some(),
    )
    .ok_or_else(invalid)?;
    authorize_call(route, &tool, hooks, name, arguments).await
}

pub(super) async fn authorize_call(
    route: &Route<'_>,
    tool: &Tool,
    hooks: Arc<crate::engine::hooks::HookChain>,
    name: &str,
    arguments: Option<JsonObject>,
) -> Result<AuthorizedCall, ErrorData> {
    let original = Value::Object(arguments.clone().unwrap_or_default());
    route.check(METHOD, Some(name), Some(&original)).await?;
    let call = AuthorizedCall::prepare(hooks, route.alias, name, arguments)
        .await
        .map_err(|_| denied())?;
    if call.request.server != route.alias || call.request.tool != name {
        return Err(denied());
    }
    let effective = Value::Object(call.request.arguments.clone().unwrap_or_default());
    bounded(&effective, MAX_REQUEST_BYTES)?;
    if effective != original {
        route.check(METHOD, Some(name), Some(&effective)).await?;
    }
    if !validator(&tool.input_schema).is_some_and(|schema| schema.is_valid(&effective)) {
        return Err(invalid());
    }
    Ok(call)
}

fn check_output(tool: &Tool, result: &CallToolResult) -> Result<(), ErrorData> {
    bounded(result, MAX_RESPONSE_BYTES)?;
    if let Some(schema) = &tool.output_schema {
        let valid = match &result.structured_content {
            Some(data) => validator(schema).is_some_and(|schema| schema.is_valid(data)),
            None => result.is_error == Some(true),
        };
        if !valid {
            return Err(ErrorData::internal_error(
                "Invalid structured tool result",
                None,
            ));
        }
    }
    Ok(())
}

pub(super) async fn finish(
    runtime: &Engine,
    route: &Route<'_>,
    call: AuthorizedCall,
    result: CallToolResult,
) -> Result<CallToolResult, ErrorData> {
    let tool = lookup(
        runtime,
        route.router.manager,
        &route.source,
        route.alias,
        &call.request.tool,
        route.router.caller.app_source.is_some(),
    )
    .ok_or_else(invalid)?;
    finish_call(Some(runtime), route, &tool, call, result).await
}

pub(super) async fn finish_call(
    runtime: Option<&Engine>,
    route: &Route<'_>,
    tool: &Tool,
    call: AuthorizedCall,
    result: CallToolResult,
) -> Result<CallToolResult, ErrorData> {
    check_output(tool, &result)?;
    let attached = runtime.is_some()
        && apps::bridge::attached(
            route,
            &call.request.tool,
            &Value::Object(call.request.arguments.clone().unwrap_or_default()),
        )
        .await;
    let output = call
        .finish(serde_json::to_value(result).map_err(|_| invalid())?)
        .await
        .map_err(|_| denied())?;
    let mut result: CallToolResult = serde_json::from_value(output).map_err(|_| invalid())?;
    check_output(tool, &result)?;
    result.result_type = Some(ResultType::COMPLETE);
    // Private state requires an authorized host or isolated callback.
    if attached || route.router.caller.app_source.is_some() {
        apps::blocks(runtime.ok_or_else(denied)?, route, &mut result.content).await?;
        routing::filter_meta(&mut result.meta);
    } else {
        let mapper = route.mapper();
        result.content.retain(|item| !apps::bridge::is_view(item));
        for item in &mut result.content {
            mapper.block(item).await?;
        }
        result.meta = None;
    }
    bounded(&result, MAX_RESPONSE_BYTES)?;
    Ok(result)
}

pub(crate) async fn call(
    runtime: &Engine,
    request: &CallToolRequestParams,
    context: &RequestContext<RoleServer>,
) -> Option<Result<CallToolResponse, ErrorData>> {
    let (alias, name) = request.name.split_once("__")?;
    let manager = runtime.mcp_client_manager()?;
    if !manager.proxy().enabled(alias, "direct_tools") {
        return None;
    }
    let router = Router::native(&manager, context);
    Some(invoke(runtime, &router, alias, name, request).await)
}

pub(super) async fn invoke(
    runtime: &Engine,
    router: &Router<'_>,
    alias: &str,
    name: &str,
    request: &CallToolRequestParams,
) -> Result<CallToolResponse, ErrorData> {
    let manager = router.manager;
    // Keep the exchange and reconnect state off the handler stack.
    router
        .run(Box::pin(async {
            bounded(request, MAX_REQUEST_BYTES)?;
            let route = router.route(alias, METHOD)?;
            let call = prepare(runtime, &route, name, request.arguments.clone()).await?;
            let args = Value::Object(call.request.arguments.clone().unwrap_or_default());
            let mut round = elicitation::begin(
                &route,
                METHOD,
                name,
                Some(&args),
                request.request_state.clone(),
                request.input_responses.clone(),
            )
            .await?;
            let mut params = CallToolRequestParams::new(name.to_owned());
            params.arguments = call.request.arguments.clone();
            params.meta = if router.caller.app_source.is_some() {
                apps::request_meta(&route)
            } else {
                round.meta.clone()
            };
            if !route.source.info.protocol_version.has_initialize()
                && apps::bridge::attached(&route, name, &args).await
            {
                apps::bridge::declare(&mut params.meta);
            }
            params.request_state = round.state.clone();
            params.input_responses = round.responses.clone();
            route
                .approve(METHOD, request.request_state.is_some())
                .await?;
            manager
                .service_io()
                .check("mcp.call", json!({"server":alias, "tool":name}))
                .map_err(|_| denied())?;

            // A catalog refresh while awaiting policy must not redirect the call.
            let current = manager.source(alias).ok_or_else(unavailable)?;
            if current.generation != route.source.generation
                || !Arc::ptr_eq(&current.tools, &route.source.tools)
            {
                return Err(unavailable());
            }
            let reservation = super::tasks::reserve(&route, &mut params).await?;
            let response = legacy::exchange(&route, METHOD, name, params, &mut round).await;
            if let Ok(CallToolResponse::Task(result)) = response {
                return Ok(super::tasks::save(reservation, result).await?.into());
            }
            super::tasks::release(reservation).await;
            match response {
                Ok(CallToolResponse::Complete(result)) => {
                    Ok(finish(runtime, &route, call, result).await?.into())
                }
                Ok(CallToolResponse::InputRequired(input)) => {
                    Ok(round.finish(&route, input).await?.into())
                }
                Ok(_) => Err(ErrorData::internal_error("Unexpected tool response", None)),
                Err(error) if transport_failed(&error) => {
                    let _ = manager.reconnect(alias, route.source.generation).await;
                    Err(ErrorData::internal_error(
                        "Tool outcome unknown after disconnect. Request was not retried.",
                        None,
                    ))
                }
                Err(error) => Err(upstream(error)),
            }
        }))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_names_do_not_overlap_configured_prefixes() {
        let prefixes = ["runjs__", "remote-", "wasm__"];
        for alias in ["runjs", "remote-east", "wasm"] {
            assert!(qualified(alias, "search", &prefixes).is_none());
        }
        for name in ["", "bad name", "foo/bar", "☀"] {
            assert!(qualified("east", name, &prefixes).is_none());
        }
        assert!(qualified("east", &"x".repeat(123), &prefixes).is_none());
        assert_eq!(
            qualified("east", &"x".repeat(122), &prefixes)
                .unwrap()
                .len(),
            128
        );
        assert_eq!(
            qualified("east", "v2.search__docs", &prefixes).as_deref(),
            Some("east__v2.search__docs")
        );
    }

    #[test]
    fn schema_validation_is_offline_and_rejects_broken_references() {
        for reference in [
            "https://example.org/schema",
            "file:///etc/schema",
            "#/$defs/missing",
        ] {
            let schema = json!({"type":"object", "properties":{"a":{"$ref":reference}}});
            assert!(
                validator(schema.as_object().unwrap()).is_none(),
                "{reference}"
            );
        }
        let schema = json!({"type":"object", "properties":{"a":{"$ref":"#/$defs/T"}}, "$defs":{"T":{"type":"integer"}}});
        let check = validator(schema.as_object().unwrap()).unwrap();
        assert!(check.is_valid(&json!({"a":1})));
        assert!(!check.is_valid(&json!({"a":"one"})));
    }
}
