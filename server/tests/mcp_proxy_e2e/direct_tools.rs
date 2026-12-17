use super::*;

fn params(name: &str, query: &str) -> CallToolRequestParams {
    CallToolRequestParams::new(name.to_owned())
        .with_arguments([("query".into(), json!(query))].into_iter().collect())
}

fn calls(dir: &Path, alias: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.join(alias))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn direct_server(dir: &Path, stateful: bool) -> Command {
    let sources: Vec<_> = ["east", "west"].iter().map(|alias| json!({
        "name": alias, "transport":"stdio", "command": PYTHON,
        "args": [concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/direct_tools.py"),alias,dir.join(alias)],
    })).collect();
    let command = server(dir, stateful, json!(sources), false);
    modify_policies(dir, |policies| {
        policies["mcp_tools"] = json!({
            "pre":[{"url":r#"inline:js:function pre(i) {
                if (i.arguments.query === "veto") return false
                if (i.arguments.query === "redirect") i.server = "west"
                if (i.arguments.query === "mutate") i.arguments.query = "rewritten"
                if (i.arguments.query === "invalid") i.arguments.query = 7
                return {allow:true, input:i}
            }"#}],
            "post":[{"url":r#"inline:js:function post(i,o) {
                if (i.arguments.query === "post-veto") return false
                o.content[0].text += "-post"
                return {output:o}
            }"#}],
        });
        policies["service"] = json!({"pre":[{"url":r#"inline:js:function pre(i) {
            return { allow: !(i.operation === "mcp.call" && i.metadata.tool === "blocked") }
        }"#}]});
    });
    command
}

#[tokio::test]
async fn gateway_only_forwards_authorized_calls_and_rejects_local_tools() {
    for (http, stateful) in [(false, false), (true, true)] {
        let directory = tempfile::tempdir().unwrap();
        let mut command = direct_server(directory.path(), stateful);
        command.arg("--gateway-only");
        let (client, _proxy) = if http {
            let (child, url, token) = launch_http(command).await;
            (
                catalog_client(url.replace("/mcp", "/gateway"), &token).await,
                Some(child),
            )
        } else {
            start_client(command, false).await
        };
        let tools = client.list_all_tools().await.unwrap();
        assert!(tools.iter().any(|tool| tool.name == "east__search"));
        assert!(
            tools
                .iter()
                .all(|tool| tool.name.starts_with("east__") || tool.name.starts_with("west__"))
        );
        let resources = client.list_all_resources().await.unwrap();
        assert!(resources.iter().all(|r| !r.uri.starts_with("docs://")));
        assert!(read(&client, "docs://tools").await.is_err());
        let remote = read(&client, "east+docs://readme").await.unwrap();
        assert_eq!(remote["contents"][0]["text"], "east");
        let run = CallToolRequestParams::new("run_js")
            .with_arguments([("code".into(), json!("1 + 1"))].into_iter().collect());
        assert!(client.call_tool(run).await.is_err());
        for name in [
            "http_function_list",
            "runjs__east__search",
            "list_executions",
            "east__blocked",
        ] {
            assert!(client.call_tool(params(name, "q")).await.is_err(), "{name}");
        }
        assert!(calls(directory.path(), "east").is_empty());
        let result = client
            .call_tool(params("east__search", "mutate"))
            .await
            .unwrap();
        assert_eq!(json!(result)["content"][0]["text"], "rewritten-post");
        client.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn gateway_only_omits_http_execution_routes() {
    let directory = tempfile::tempdir().unwrap();
    let mut command = direct_server(directory.path(), false);
    command.env("MCP_V8_GATEWAY_ONLY", "true");
    let (_child, url, token) = launch_http(command).await;
    let base = url.strip_suffix("/mcp").unwrap();
    let client = reqwest::Client::new();
    let spec = client
        .get(format!("{base}/api-doc/openapi.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(spec.status().as_u16(), 200);
    assert_eq!(spec.json::<Value>().await.unwrap()["paths"], json!({}));
    for path in ["/api/exec", "/functions/v1/demo", "/mcp"] {
        let response = client
            .post(format!("{base}{path}"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 404, "{path}");
    }
}

async fn catalog_client(url: String, token: &str) -> Client {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url).auth_header(token.to_owned()),
    );
    ClientConfig::default()
        .serve_with_lifecycle(transport, modern())
        .await
        .unwrap()
}

#[tokio::test]
async fn http_interfaces_are_independent_and_default_on() {
    for mask in 0..8 {
        let (exec, mcp, gateway) = (mask & 1 != 0, mask & 2 != 0, mask & 4 != 0);
        let directory = tempfile::tempdir().unwrap();
        let mut command = direct_server(directory.path(), false);
        // Leave all three unset when checking the default deployment.
        if !exec {
            command.args(["--http-exec", "false"]);
        }
        if !mcp {
            command.env("MCP_V8_HTTP_MCP", "false");
        }
        if !gateway {
            let path = directory.path().join("config.json");
            let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            config["http_gateway"] = json!(false);
            std::fs::write(path, config.to_string()).unwrap();
        }
        let (_child, url, token) = launch_http(command).await;
        let base = url.strip_suffix("/mcp").unwrap();
        let http = reqwest::Client::new();
        let response = http
            .post(format!("{base}/api/exec"))
            .bearer_auth(&token)
            .json(&json!({"code":"1 + 1"}))
            .send()
            .await
            .unwrap();
        if exec {
            assert!(response.status().is_success(), "mask {mask}: {response:?}");
        } else {
            assert_eq!(response.status().as_u16(), 404);
        }
        for (path, enabled) in [("/gateway", gateway), ("/mcp", mcp)] {
            let endpoint = format!("{base}{path}");
            if !enabled {
                for suffix in ["", "/"] {
                    let response = http
                        .post(format!("{endpoint}{suffix}"))
                        .bearer_auth(&token)
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(response.status().as_u16(), 404, "mask {mask}: {path}");
                }
                continue;
            }
            assert_eq!(
                http.post(&endpoint).send().await.unwrap().status().as_u16(),
                401
            );
            let client = catalog_client(endpoint, &token).await;
            let tools = client.list_all_tools().await.unwrap();
            let has = |name: &str| tools.iter().any(|tool| tool.name == name);
            assert!(has("east__search"));
            assert_eq!(has("run_js"), path == "/mcp");
            assert_eq!(has("runjs__east__search"), path == "/mcp");
            let run = CallToolRequestParams::new("run_js")
                .with_arguments([("code".into(), json!("1 + 1"))].into_iter().collect());
            assert_eq!(client.call_tool(run).await.is_ok(), path == "/mcp");
            client.cancel().await.unwrap();
        }
    }
}

async fn exercise(http: bool, stateful: bool) {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let command = direct_server(dir, stateful);
    let (client, _proxy) = start_client(command, http).await;
    let tools = client.list_all_tools().await.unwrap();
    let has = |name: &str| tools.iter().any(|tool| tool.name == name);
    assert!(has("run_js") && has("west__search") && has("runjs__east__search"));
    let east = json!(
        tools
            .iter()
            .find(|tool| tool.name == "east__search")
            .unwrap()
    );
    assert_eq!(east["annotations"]["readOnlyHint"], true);
    assert_eq!(east["title"], "Search");
    assert_eq!(east["_meta"]["example/label"], "safe");
    assert!(east["_meta"].get("ui").is_none());
    assert!(!has("east__view") && !has("runjs__east__view"));
    assert!(!has("east__broken") && !has("east__duplicate"));

    let stub = client
        .call_tool(params("runjs__east__search", "q"))
        .await
        .unwrap();
    assert!(
        json!(stub)["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("mcp.callTool")
    );
    for (name, query) in [
        ("east__view", "q"),
        ("east__broken", "q"),
        ("east__duplicate", "q"),
        ("east__blocked", "q"),
        ("east__search", "veto"),
        ("east__search", "redirect"),
        ("east__search", "invalid"),
    ] {
        assert!(
            client.call_tool(params(name, query)).await.is_err(),
            "{name}({query})"
        );
    }
    assert!(calls(dir, "east").is_empty() && calls(dir, "west").is_empty());

    let result = json!(
        client
            .call_tool(params("east__search", "mutate"))
            .await
            .unwrap()
    );
    assert_eq!(result["structuredContent"]["source"], "east");
    assert_eq!(result["content"][0]["text"], "rewritten-post");
    assert_eq!(result["content"][1]["data"], "AAE=");
    assert_eq!(result["content"][2]["uri"], "east+docs://readme");
    assert!(result.get("_meta").is_none());
    assert_eq!(calls(dir, "east")[0]["name"], "search");
    assert_eq!(
        calls(dir, "east")[0]["arguments"],
        json!({"query":"rewritten"})
    );
    assert!(calls(dir, "west").is_empty());
    let error = client
        .call_tool(params("west__search", "error"))
        .await
        .unwrap();
    assert_eq!(error.is_error, Some(true));
    let protocol = client
        .call_tool(params("east__search", "protocol"))
        .await
        .unwrap_err();
    assert!(matches!(protocol, ServiceError::McpError(e) if e.code == ErrorCode::INVALID_PARAMS));
    for query in ["bad-link", "bad-output", "post-veto"] {
        assert!(
            client
                .call_tool(params("east__search", query))
                .await
                .is_err(),
            "{query}"
        );
    }
    let disconnect = client
        .call_tool(params("east__search", "disconnect"))
        .await
        .unwrap_err();
    assert!(matches!(
        disconnect, ServiceError::McpError(e)
            if e.code == ErrorCode::INTERNAL_ERROR && e.message.contains("not retried")
    ));
    assert!(
        client
            .list_all_tools()
            .await
            .unwrap()
            .iter()
            .any(|tool| tool.name == "east__search")
    );
    let east = calls(dir, "east");
    assert_eq!(
        east.iter()
            .filter(|p| p["arguments"]["query"] == "disconnect")
            .count(),
        1
    );
    assert_eq!(calls(dir, "west").len(), 1);
}

#[tokio::test]
async fn direct_tool_hooks_and_no_replay() {
    for http in [false, true] {
        for stateful in [false, true] {
            timeout(Duration::from_secs(60), exercise(http, stateful))
                .await
                .unwrap();
        }
    }
}

async fn app_client(url: &str, token: &str, mime: &str) -> Client {
    let mut config = ClientConfig::default();
    config.capabilities.extensions = Some(
        serde_json::from_value(json!({
            "io.modelcontextprotocol/ui": {"mimeTypes": [mime]}
        }))
        .unwrap(),
    );
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url.to_owned()).auth_header(token.to_owned()),
    );
    config
        .serve_with_lifecycle(transport, modern())
        .await
        .unwrap()
}

fn isolated_apps(dir: &Path, interactive: bool) -> Command {
    let sources: Vec<_> = ["east", "west"].iter().map(|alias| json!({
        "name": alias, "transport":"stdio", "command": PYTHON,
        "args": [concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/direct_tools.py"),alias,dir.join(alias),
            if interactive {"interactive"} else {"static"}],
        "trusted": true,
    })).collect();
    let command = server(dir, false, json!(sources), false);
    modify_policies(dir, |p| {
        p["mcp_tools"] = p["console"].clone();
        p["mcp_proxy"] = json!({"policies":[{"rule":"data.proxy.allow","url":r#"inline:rego:package proxy
            import rego.v1
            default allow := false
            allow if {
                input.surface == "app"
                input.caller.transport == "http"
                input.caller.subject == "reader"
                input.caller.app_source == input.server
                not input.arguments.ui.permissions.camera
                object.get(input, "name", "") != "blocked"
            }"#}]});
    });
    command
}

#[tokio::test]
async fn authenticated_app_views_are_bound_to_one_source() {
    const MIME: &str = "text/html;profile=mcp-app";
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let (_process, root, token) = launch_http(isolated_apps(dir, false)).await;
    let aggregate = app_client(&root, &token, MIME).await;
    assert!(
        aggregate
            .call_tool(params("east__search", "q"))
            .await
            .is_err()
    );
    let unqualified = app_client(&format!("{root}/apps/east"), &token, "text/html").await;
    assert!(unqualified.list_all_tools().await.is_err());
    assert!(unqualified.call_tool(params("view", "q")).await.is_err());
    for alias in ["east", "west"] {
        let client = app_client(&format!("{root}/apps/{alias}"), &token, MIME).await;
        let tools = client.list_all_tools().await.unwrap();
        let names: Vec<_> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(names, ["search", "view", "legacy"]);
        assert_eq!(json!(tools[2])["_meta"]["ui"]["resourceUri"], "ui://legacy");
        assert!(json!(tools[2])["_meta"].get("ui/resourceUri").is_none());
        let pages = client.list_all_resources().await.unwrap();
        assert_eq!(pages.len(), 2);
        let page = json!(
            client
                .read_resource(ReadResourceRequestParams::new("ui://dashboard"))
                .await
                .unwrap()
        );
        let view = &page["contents"][0];
        assert_eq!(view["mimeType"], MIME);
        assert_eq!(view["text"], format!("<main>{alias}</main>\n"));
        assert_eq!(
            view["_meta"]["ui"]["csp"]["connectDomains"][0],
            "https://api.example.org"
        );
        for uri in ["ui://legacy", "ui://unknown", "ui://west/dashboard"] {
            assert!(
                client
                    .read_resource(ReadResourceRequestParams::new(uri))
                    .await
                    .is_err()
            );
        }
        for name in ["private", "conflict", "blocked", "run_js", "west__search"] {
            assert!(client.call_tool(params(name, "q")).await.is_err());
        }
        for name in ["search", "view"] {
            let response = json!(client.call_tool(params(name, "q")).await.unwrap());
            assert_eq!(response["structuredContent"]["source"], alias);
            assert_eq!(response["_meta"]["private"], "app-only");
            let uri = response["content"][2]["uri"].as_str().unwrap();
            assert_eq!(uri, "docs://readme");
            let linked = json!(
                client
                    .read_resource(ReadResourceRequestParams::new(uri))
                    .await
                    .unwrap()
            );
            assert_eq!(linked["contents"][0]["text"], alias);
        }
        assert_eq!(calls(dir, alias).len(), 2);
    }
}

#[tokio::test]
async fn aggregate_bridge_qualifies_views_without_granting_callback_identity() {
    const MIME: &str = "text/html;profile=mcp-app";
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let sources: Vec<_> = ["east", "west"].iter().map(|alias| json!({
        "name":alias, "transport":"stdio", "command": PYTHON, "trusted":true,
        "args":[concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/direct_tools.py"),alias,dir.join(alias)],
    })).collect();
    let command = server(dir, false, json!(sources), false);
    modify_policies(dir, |p| {
        p["mcp_tools"] = p["console"].clone();
        p["mcp_proxy"] = json!({"policies":[{"url":r#"inline:rego:package mcp.proxy
            import rego.v1
            default allow := false
            allow if {
                input.surface in {"mcp", "bridge"}
                input.caller.subject == "reader"
                not input.caller.app_source
                not input.arguments.ui.permissions.camera
            }"#}]});
    });
    let (_process, root, token) = launch_http(command).await;
    let host = app_client(&root, &token, MIME).await;
    let tools = host.list_all_tools().await.unwrap();
    let pages = host.list_all_resources().await.unwrap();
    assert!(!tools.iter().any(|t| t.name.ends_with("__view")));
    for alias in ["east", "west"] {
        let address = format!("ui://{alias}/dashboard");
        let name = format!("{alias}__search");
        let descriptor = tools.iter().find(|t| t.name == name).unwrap();
        assert_eq!(json!(descriptor)["_meta"]["ui"]["resourceUri"], address);
        assert!(
            pages
                .iter()
                .any(|r| r.uri == address && r.mime_type.as_deref() == Some(MIME))
        );
        let page = read(&host, &address).await.unwrap();
        assert_eq!(page["contents"][0]["uri"], address);
        assert_eq!(
            page["contents"][0]["text"],
            format!("<main>{alias}</main>\n")
        );
        assert_eq!(
            page["contents"][0]["_meta"]["ui"]["csp"]["connectDomains"][0],
            "https://api.example.org"
        );
        assert!(read(&host, &format!("ui://{alias}/legacy")).await.is_err());
        let response = json!(host.call_tool(params(&name, "view-link")).await.unwrap());
        assert_eq!(response["structuredContent"]["source"], alias);
        assert_eq!(
            response["content"][2]["uri"],
            format!("{alias}+docs://readme")
        );
        assert_eq!(response["content"][3]["uri"], address);
        assert_eq!(response["content"][4]["resource"]["uri"], address);
        assert_eq!(
            response["content"][4]["resource"]["_meta"]["ui"]["prefersBorder"],
            true
        );
        assert_eq!(response["_meta"]["private"], "app-only");
        assert!(
            host.call_tool(params(&format!("{alias}__view"), "q"))
                .await
                .is_err()
        );
    }
    for uri in [
        "ui://dashboard",
        "ui://east/west/dashboard",
        "ui://west/unknown",
    ] {
        assert!(read(&host, uri).await.is_err());
    }
    let isolated = app_client(&format!("{root}/apps/east"), &token, MIME).await;
    assert!(isolated.call_tool(params("view", "q")).await.is_err());
    let fallback = app_client(&root, &token, "text/html").await;
    assert!(read(&fallback, "ui://east/dashboard").await.is_err());
    let tools = fallback.list_all_tools().await.unwrap();
    assert!(
        tools
            .iter()
            .all(|tool| json!(tool)["_meta"].get("ui").is_none())
    );
    let output = json!(
        fallback
            .call_tool(params("east__search", "view-link"))
            .await
            .unwrap()
    );
    assert_eq!(output["content"].as_array().unwrap().len(), 3);
    assert_eq!(output["structuredContent"]["source"], "east");
    assert!(output.get("_meta").is_none());
}

#[tokio::test]
async fn tool_headers_follow_the_effective_invocation() {
    let url = producer_url(
        |headers, request| match request["method"].as_str().unwrap() {
            "server/discover" => json!({
                "supportedVersions":[VERSION], "resultType":"complete",
                "capabilities":{"tools":{}}, "cacheScope":"private", "ttlMs":0
            }),
            "tools/list" => json!({
                "tools":[{"name":"search", "inputSchema":{
                    "type":"object", "required":["query"], "properties":{
                        "query":{"type":"string", "x-mcp-header":"Query"}
                    }
                }}],
                "resultType":"complete", "cacheScope":"private", "ttlMs":0
            }),
            "tools/call" => {
                assert_eq!(headers["mcp-method"], "tools/call");
                assert_eq!(headers["mcp-name"], "search");
                assert_eq!(headers["mcp-param-query"], "rewritten");
                assert!(!headers.contains_key("authorization"));
                assert_eq!(request["params"]["name"], "search");
                assert_eq!(request["params"]["arguments"], json!({"query":"rewritten"}));
                json!({"resultType":"complete", "content":[{"type":"text","text":"done"}]})
            }
            other => panic!("unexpected method {other}"),
        },
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let command = server(
        dir,
        false,
        json!([{
            "name":"east","transport":"http","url":url
        }]),
        false,
    );
    modify_policies(dir, |p| {
        p["mcp_tools"] = json!({"pre":[{"url":r#"inline:js:function pre(i) {
            i.arguments.query = "rewritten"
            return {allow:true, input:i}
        }"#}]});
    });
    let (client, _proxy) = start_client(command, true).await;
    let tools = client.list_all_tools().await.unwrap();
    assert!(tools.iter().any(|tool| tool.name == "east__search"));
    let result = client
        .call_tool(params("east__search", "original"))
        .await
        .unwrap();
    assert_eq!(json!(result)["content"][0]["text"], "done");
    client.cancel().await.unwrap();
}

/// Execute the returned view script in a separate V8 process with no MCP
/// sources or network grants. Only serialized postMessage traffic crosses
/// the boundary. The host alone owns the authenticated MCP client.
struct Sandbox {
    client: Client,
    heap: Option<String>,
}

impl Sandbox {
    async fn run(&mut self, code: &str) -> Value {
        let mut args = json!({"code":format!("globalThis.frames = [];\n{code}\nconsole.log(JSON.stringify(frames));"), "wait":true});
        if let Some(heap) = &self.heap {
            args["heap"] = json!(heap);
        }
        let reply = self
            .client
            .call_tool(
                CallToolRequestParams::new("run_js")
                    .with_arguments(args.as_object().unwrap().clone()),
            )
            .await
            .unwrap();
        let result: Value =
            serde_json::from_str(&reply.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(result["status"], "completed", "{result}");
        self.heap = Some(result["heap"].as_str().unwrap().to_string());
        serde_json::from_str(result["output"].as_str().unwrap().trim()).unwrap()
    }
    async fn post(&mut self, data: Value) -> Value {
        self.run(&format!("globalThis.onmessage?.({{data: {data}}});"))
            .await
    }
}

#[tokio::test]
async fn sandboxed_views_initialize_follow_links_and_stop_at_teardown() {
    timeout(Duration::from_secs(45), async {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let (_process, root, token) = launch_http(isolated_apps(dir, true)).await;
        for alias in ["east", "west"] {
            let client = app_client(
                &format!("{root}/apps/{alias}"),
                &token,
                "text/html;profile=mcp-app",
            )
            .await;
            let page = read(&client, "ui://dashboard").await.unwrap();
            let html = page["contents"][0]["text"].as_str().unwrap();
            let script = html
                .split_once("<script>")
                .unwrap()
                .1
                .split_once("</script>")
                .unwrap()
                .0;
            let state = tempfile::tempdir().unwrap();
            let (guest, _) =
                start_client(server(state.path(), true, json!([]), false), false).await;
            let mut view = Sandbox {
                client: guest,
                heap: None,
            };
            let init = view
                .run(&format!(
                    "globalThis.parent = {{postMessage: frame => frames.push(frame)}};\n{script}"
                ))
                .await;
            assert_eq!(init[0]["method"], "ui/initialize");
            let frames = view.post(json!({"jsonrpc":"2.0","id":1,"result":{
                "protocolVersion":init[0]["params"]["protocolVersion"],
                "hostInfo":{"name":"fixture","version":"1"}, "hostCapabilities":{}, "hostContext":{}
            }})).await;
            assert_eq!(frames[0]["method"], "ui/notifications/initialized");
            assert_eq!(frames[1]["method"], "tools/call");
            assert_eq!(frames[1]["params"]["name"], "search");
            // Load the selected source's schema before dispatch so the HTTP
            // client can derive the required Mcp-Param-Query header.
            let tools = client.list_all_tools().await.unwrap();
            assert!(tools.iter().any(|tool| tool.name == "search"));
            let tool = client
                .call_tool(serde_json::from_value(frames[1]["params"].clone()).unwrap())
                .await
                .unwrap();
            assert_eq!(json!(tool)["structuredContent"]["source"], alias);
            let frames = view
                .post(json!({"jsonrpc":"2.0","id":2,"result":tool}))
                .await;
            assert_eq!(frames[0]["method"], "resources/read");
            let uri = frames[0]["params"]["uri"].as_str().unwrap();
            assert_eq!(uri, "docs://readme");
            let linked = read(&client, uri).await.unwrap();
            let ready = view
                .post(json!({"jsonrpc":"2.0","id":3,"result":linked}))
                .await;
            assert_eq!(ready[0]["method"], "ui/notifications/size-changed");
            let done = view
                .post(json!({"jsonrpc":"2.0","method":"ui/resource-teardown","params":{},"id":4}))
                .await;
            assert_eq!(done, json!([{"jsonrpc":"2.0","id":4,"result":{}}]));
            assert_eq!(
                view.post(json!({"jsonrpc":"2.0","id":1,"result":{}})).await,
                json!([])
            );
            assert_eq!(calls(dir, alias).len(), 1);
            view.client.cancel().await.unwrap();
            client.cancel().await.unwrap();
        }
    })
    .await
    .unwrap();
}
