//! An authenticated host can preload a model-visible view on the aggregate
//! endpoint. This address selects a document, never a callback principal.
//! Only the separate source endpoint establishes the app callback scope.
use super::*;
use std::collections::HashMap;

fn host(router: &Router<'_>, alias: &str) -> bool {
    router.modern
        && router.caller.transport == Transport::Http
        && router.caller.subject.is_some()
        && router.caller.execution_id.is_none()
        && router.caller.app_source.is_none()
        && router.manager.proxy().enabled(alias, "apps")
        && router
            .context
            .and_then(|c| c.client_capabilities())
            .as_ref()
            .is_some_and(supports_ui)
}

pub(super) fn qualified(alias: &str, uri: &str) -> Result<String, ErrorData> {
    let suffix = uri
        .strip_prefix("ui://")
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)?;
    Ok(format!("ui://{alias}/{suffix}"))
}

/// On the aggregate endpoint the ordinary request and the bridge must
/// both be authorized. The isolated endpoint already has the app scope.
pub(super) async fn check(
    route: &Route<'_>,
    method: &str,
    id: Option<&str>,
    args: Option<&Value>,
) -> Result<(), ErrorData> {
    route.check(method, id, args).await?;
    if route.router.caller.app_source.is_some() {
        return Ok(());
    }
    if !host(route.router, route.alias) {
        return Err(denied());
    }
    authorize_surface(
        route.router.manager,
        &route.router.caller,
        "bridge",
        route.alias,
        method,
        id,
        args,
    )
    .await
}

pub(crate) async fn metadata(runtime: &Engine, route: &Route<'_>) -> HashMap<String, Value> {
    let mut views = HashMap::new();
    if !host(route.router, route.alias) {
        return views;
    }
    let Ok(tools) = AppService::visible(runtime, route).await else {
        return views;
    };
    for tool in tools {
        let Some(uri) = view_uri(&tool) else { continue };
        let Ok(address) = qualified(route.alias, uri) else {
            continue;
        };
        let mut ui = tool
            .meta
            .as_ref()
            .and_then(|m| m.get("ui"))
            .cloned()
            .unwrap_or_default();
        ui["resourceUri"] = Value::String(address);
        views.insert(tool.name.to_string(), ui);
    }
    views
}

pub(crate) async fn list(
    runtime: &Engine,
    router: &Router<'_>,
    request: Option<PaginatedRequestParams>,
    docs: Vec<Resource>,
) -> Result<ListResourcesResult, ErrorData> {
    let first = request.as_ref().is_none_or(|r| r.cursor.is_none());
    let mut page = router.list::<ListResourcesResult>(request, docs).await?;
    if !first {
        return Ok(page);
    }
    let mut seen = HashSet::new();
    for alias in router
        .manager
        .proxy()
        .servers()
        .filter(|alias| host(router, alias))
    {
        let Ok(route) = router.route(alias, "resources/list") else {
            continue;
        };
        if check(&route, "resources/list", None, None).await.is_err() {
            continue;
        }
        let Ok(views) = AppService::visible(runtime, &route).await else {
            continue;
        };
        for tool in views {
            if let Some(uri) = view_uri(&tool)
                && check(&route, "resources/list", Some(uri), None)
                    .await
                    .is_ok()
                && let Ok(address) = qualified(alias, uri)
                && seen.insert(address.clone())
            {
                page.resources.push(
                    Resource::new(address, format!("{alias}__{}", tool.name)).with_mime_type(MIME),
                );
            }
        }
    }
    bounded(&page, MAX_RESPONSE_BYTES)?;
    Ok(page)
}

pub(crate) async fn read(
    runtime: &Engine,
    router: &Router<'_>,
    mut request: ReadResourceRequestParams,
) -> Result<ReadResourceResponse, ErrorData> {
    bounded(&request, MAX_REQUEST_BYTES)?;
    let (alias, path) = request
        .uri
        .strip_prefix("ui://")
        .and_then(|p| p.split_once('/'))
        .ok_or_else(invalid)?;
    if path.is_empty() || !host(router, alias) {
        return Err(denied());
    }
    let alias = alias.to_owned();
    request.uri = format!("ui://{path}");
    let route = router.route(&alias, "resources/read")?;
    read_source(runtime, &route, request).await
}

/// The grant is specific to this invocation and the descriptor's UI
/// resource. A host cannot obtain private data by merely advertising Apps.
pub(crate) async fn attached(route: &Route<'_>, name: &str, args: &Value) -> bool {
    if !host(route.router, route.alias) {
        return false;
    }
    let Some(tool) = route
        .source
        .tools
        .iter()
        .find(|t| t.name == name)
        .and_then(|t| normalized(t, "model"))
    else {
        return false;
    };
    let Some(uri) = view_uri(&tool) else {
        return false;
    };
    check(route, "tools/list", None, None).await.is_ok()
        && check(route, "tools/list", Some(name), None).await.is_ok()
        && check(route, "tools/call", Some(name), Some(args))
            .await
            .is_ok()
        && check(route, "resources/read", Some(uri), None)
            .await
            .is_ok()
}

pub(crate) fn declare(meta: &mut Option<RequestMetaObject>) {
    let meta = meta.get_or_insert_default();
    let mut caps = meta.client_capabilities().unwrap_or_default();
    caps.extensions
        .get_or_insert_default()
        .extend(client_capabilities().extensions.unwrap_or_default());
    meta.set_client_capabilities(caps);
}

// Ordinary model clients still receive the non-UI output. Discard any
// private, view-only references before the shared content mapper runs.
pub(crate) fn is_view(item: &ContentBlock) -> bool {
    let uri = match item {
        ContentBlock::ResourceLink(link) => &link.uri,
        ContentBlock::Resource(embedded) => match &embedded.resource {
            ResourceContents::TextResourceContents { uri, .. }
            | ResourceContents::BlobResourceContents { uri, .. } => uri,
            _ => return false,
        },
        _ => return false,
    };
    uri.starts_with("ui://")
}
