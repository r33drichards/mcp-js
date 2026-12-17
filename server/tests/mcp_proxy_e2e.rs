//! A real rmcp client, mcp-js and two independent recording sources. East uses
//! stdio and an empty source cursor. West uses Streamable HTTP. Neither has tools.
#[path = "support/approval.rs"]
mod approval;
#[path = "mcp_proxy_e2e/bearer.rs"]
mod bearer;
#[path = "mcp_proxy_e2e/compatibility.rs"]
mod compatibility;
#[path = "mcp_proxy_e2e/defaults.rs"]
mod defaults;
#[path = "mcp_proxy_e2e/direct_tools.rs"]
mod direct_tools;
#[path = "mcp_proxy_e2e/event_stream.rs"]
mod event_stream;
#[path = "mcp_proxy_e2e/events.rs"]
mod events;
#[path = "mcp_proxy_e2e/extended_filters.rs"]
mod extended_filters;
#[path = "mcp_proxy_e2e/guest_callbacks.rs"]
mod guest_callbacks;
#[path = "mcp_proxy_e2e/interactions.rs"]
mod interactions;
#[path = "mcp_proxy_e2e/legacy_inputs.rs"]
mod legacy_inputs;
#[path = "mcp_proxy_e2e/legacy_sources.rs"]
mod legacy_sources;
#[path = "mcp_proxy_e2e/logging.rs"]
mod logging;
#[path = "mcp_proxy_e2e/sse.rs"]
mod sse;
#[path = "mcp_proxy_e2e/subscriptions.rs"]
mod subscriptions;
#[path = "mcp_proxy_e2e/tasks.rs"]
mod tasks;
#[path = "mcp_proxy_e2e/webhooks.rs"]
mod webhooks;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{EncodingKey, Header};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient, ServiceError, ServiceExt,
    model::{
        CallToolRequestParams, ClientConfig, CompletionContext, ErrorCode, GetPromptRequestParams,
        GetSkillRequestParams, PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams,
        SkillResources,
    },
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::{sleep, timeout},
};

const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };
const SOURCE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mcp_proxy.py");
const TEMPLATE: &str = "wiki://pages/{id}{?lang}";
const VERSION: &str = "2026-07-28";
type Client = RunningService<RoleClient, ClientConfig>;

// HTTP page continuations must work across freshly created services under
// the same verified identity. Only the outer client receives this token.
async fn authenticate(command: &mut Command) -> String {
    signed_tokens(command).await.0
}

async fn signed_tokens(command: &mut Command) -> (String, String) {
    let key = rand::random::<[u8; 32]>();
    let jwks = json!({"keys": [{
        "kid": "fixture", "kty": "oct", "alg": "HS256", "k": URL_SAFE_NO_PAD.encode(key)
    }]});
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/keys", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/keys",
        axum::routing::get(move || async move { axum::Json(jwks) }),
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let issuer = "https://fixture.example/";
    command.args([
        "--jwks-url",
        &url,
        "--allow-insecure-loopback-jwks",
        "--jwks-issuer",
        issuer,
        "--jwks-subject",
        "reader",
        "--jwks-audience",
        "mcp",
        "--jwks-algorithm",
        "HS256",
    ]);
    let header = Header {
        kid: Some("fixture".into()),
        ..Default::default()
    };
    let now = chrono::Utc::now().timestamp();
    let sign = |subject: &str| {
        jsonwebtoken::encode(
            &header,
            &json!({"iss":issuer, "aud":"mcp", "sub":subject, "iat":now, "exp":now+300}),
            &EncodingKey::from_secret(&key),
        )
        .unwrap()
    };
    (sign("reader"), sign("other"))
}

async fn http_source(dir: &Path) -> (Child, String) {
    let mut child = Command::new(PYTHON)
        .args([SOURCE, "west"])
        .arg(dir.join("west"))
        .arg("--http")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let port = stdout.next_line().await.unwrap().unwrap();
    (child, format!("http://127.0.0.1:{port}/mcp"))
}

// Minimal sessionless HTTP producer. The journal/state lives on the test
// side so it survives a proxy restart and can assert the exact wire values.
async fn producer_url(
    dispatch: impl Fn(axum::http::HeaderMap, &Value) -> Value + Clone + Send + Sync + 'static,
) -> String {
    use axum::{Json, Router, http::HeaderMap, routing::post};
    let app = Router::new().route(
        "/mcp",
        post(
            move |headers: HeaderMap, Json(request): Json<Value>| async move {
                let result = dispatch(headers, &request);
                Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn server(dir: &Path, stateful: bool, sources: Value, restricted: bool) -> Command {
    // Approve the method separately from any individual item. Denying one
    // manifest file must hide the whole skill, but only for its own source.
    let caller = format!(
        r#"inline:rego:package proxy
        import rego.v1
        default allow := false
        allow if {{
            input.surface in {{"mcp", "js"}}
            known_caller
            not denied
        }}
        known_caller if {{ input.caller.transport == "stdio" }}
        known_caller if {{
            input.caller.transport == "http"
            input.caller.subject == "reader"
            input.caller.issuer == "https://fixture.example/"
        }}
        denied if {{ input.uri == "memo:denied" }}
        denied if {{ input.uri == "skill://review/references/private.md" }}
        denied if {{ input.uri == "memo:http-only"; input.caller.transport != "http" }}
        denied if {{ input.surface == "js"; input.uri in {{"memo:progress", "memo:choose"}} }}
        denied if {{ input.method == "elicitation/create"; input.uri == "memo:interactive" }}
        denied if {{ input.method == "prompts/get"; input.name == "blocked" }}
        denied if {{
            {restricted}
            input.server == "east"
            input.uri == "skill://review/references/checklist.md"
        }}"#
    );
    let mut policies = json!({
        "mcp_proxy": {"policies":[{"url":caller, "rule":"data.proxy.allow"}]}
    });
    if restricted {
        policies["service"] = json!({"policies":[{
            "url":r#"inline:rego:package service
                import rego.v1
                default allow := true
                allow := false if {
                    input.operation == "mcp.proxy"
                    input.metadata.server == "east"
                    input.metadata.method == "resources/list"
                    input.metadata.continuation
                }"#,
            "rule":"data.service.allow"
        }]});
    }
    let policies: Value = serde_json::from_str(&approval::merge(policies)).unwrap();
    let config = dir.join("config.json");
    std::fs::write(
        &config,
        json!({"mcp_servers":sources, "policies":policies}).to_string(),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_server"));
    command
        .arg("--config")
        .arg(config)
        .arg("--session-db-path")
        .arg(dir.join("sessions"))
        .env("MCP_V8_HTTP_FUNCTIONS_DIR", dir.join("functions"))
        .kill_on_drop(true);
    if stateful {
        command
            .args(["--heap-store", "dir", "--heap-dir"])
            .arg(dir.join("heaps"));
    } else {
        command.args(["--heap-store", "none"]);
    }
    command
}

fn modify_policies(dir: &Path, edit: impl FnOnce(&mut Value)) {
    let path = dir.join("config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    edit(&mut config["policies"]);
    std::fs::write(path, config.to_string()).unwrap();
}

fn stdio_source(dir: &Path, alias: &str) -> Value {
    json!({"name":alias, "transport":"stdio", "command":PYTHON,
           "args":[SOURCE,alias,dir.join(alias)]})
}

fn source_calls(dir: &Path, alias: &str, method: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.join(alias))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|record| record["method"] == method)
        .collect()
}

fn resource_reads(dir: &Path, alias: &str) -> Vec<Value> {
    source_calls(dir, alias, "resources/read")
        .into_iter()
        .map(|mut record| record["params"].take())
        .collect()
}

fn modern() -> ClientLifecycleMode {
    ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    }
}

async fn start_client(command: Command, http: bool) -> (Client, Option<Child>) {
    connect(command, http, ClientConfig::default()).await
}

async fn launch_http(mut command: Command) -> (Child, String, String) {
    let token = authenticate(&mut command).await;
    let (child, url) = http_endpoint(command).await;
    (child, url, token)
}

async fn http_endpoint(mut command: Command) -> (Child, String) {
    let address = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut child = command
        .arg("--http-port")
        .arg(address.port().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    while tokio::net::TcpStream::connect(address).await.is_err() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "proxy exited during startup"
        );
        sleep(Duration::from_millis(25)).await;
    }
    (child, format!("http://{address}/mcp"))
}

async fn connect<H: rmcp::ClientHandler>(
    command: Command,
    http: bool,
    handler: H,
) -> (RunningService<RoleClient, H>, Option<Child>) {
    if http {
        let (child, url, token) = launch_http(command).await;
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
        );
        (
            handler
                .serve_with_lifecycle(transport, modern())
                .await
                .unwrap(),
            Some(child),
        )
    } else {
        let transport = TokioChildProcess::new(command).unwrap();
        (
            handler
                .serve_with_lifecycle(transport, modern())
                .await
                .unwrap(),
            None,
        )
    }
}

struct Fixture {
    client: Client,
    _http_proxy: Option<Child>,
    _http_source: Child,
    directory: tempfile::TempDir,
}

impl Fixture {
    async fn start(http: bool, stateful: bool, restricted: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let (west, url) = http_source(dir).await;
        // Reverse configuration order to catch accidental insertion ordering.
        let sources = json!([
            {"name":"west", "transport":"http", "url":url},
            stdio_source(dir, "east")
        ]);
        let (client, proxy) = start_client(server(dir, stateful, sources, restricted), http).await;
        Self {
            client,
            _http_proxy: proxy,
            _http_source: west,
            directory,
        }
    }

    fn calls(&self, alias: &str, method: &str) -> Vec<Value> {
        source_calls(self.directory.path(), alias, method)
    }
}

async fn read(client: &Client, uri: &str) -> Result<Value, ServiceError> {
    let result = client
        .read_resource(ReadResourceRequestParams::new(uri))
        .await?;
    Ok(json!(result))
}

async fn assert_resources(f: &Fixture) {
    let c = &f.client;
    // No list, priming step or alias table should be required on a fresh client.
    for uri in [
        "file:///a%20b",
        "memo:insights",
        "svn+ssh://host/path?q=a%2Bb",
    ] {
        let qualified = format!("west+{uri}");
        let response = read(c, &qualified).await.unwrap();
        assert_eq!(response["resultType"], "complete");
        assert_eq!(response["cacheScope"], "private");
        assert_eq!(response["ttlMs"], 0);
        assert_eq!(response["contents"][0]["uri"], qualified);
        assert_eq!(response["contents"][0]["text"], "west");
        let calls = f.calls("west", "resources/read");
        let record = calls.last().unwrap();
        assert_eq!(record["params"]["uri"], uri);
        assert_eq!(
            record["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            VERSION
        );
        assert_eq!(record["http_name"], uri);
        assert_eq!(record["http_method"], "resources/read");
        assert_eq!(record["version"], VERSION);
        assert_eq!(record["auth"], false);
    }
    for uri in [
        "west+memo:denied",
        "west+skill://review/SKILL.md",
        "other+docs://readme",
    ] {
        assert!(read(c, uri).await.is_err(), "accepted {uri}");
    }
    let local = read(c, "docs://readme").await.unwrap();
    assert_eq!(local["contents"][0]["uri"], "docs://readme");
    assert_eq!(f.calls("west", "resources/read").len(), 3);
    assert!(f.calls("east", "resources/read").is_empty());

    let resources = c.list_all_resources().await.unwrap();
    assert_eq!(
        resources.iter().map(|r| r.uri.as_str()).collect::<Vec<_>>(),
        [
            "docs://readme",
            "docs://llms-txt",
            "docs://openapi",
            "docs://tools",
            "east+docs://readme",
            "east+memo:insights",
            "west+docs://readme",
            "west+memo:insights"
        ]
    );
    assert_eq!(resources[4].size, Some(4));
    assert_eq!(resources[4].mime_type.as_deref(), Some("text/plain"));
    assert!(resources[4].annotations.is_some());
    for (alias, cursor) in [("east", ""), ("west", "opaque-west")] {
        let calls = f.calls(alias, "resources/list");
        assert_eq!(calls.len(), 2);
        assert!(calls[0]["params"].get("cursor").is_none());
        assert_eq!(calls[1]["params"]["cursor"], cursor);
    }
    let templates = c.list_all_resource_templates().await.unwrap();
    assert_eq!(templates.len(), 4);
    assert_eq!(templates[0].uri_template, format!("east+{TEMPLATE}"));
    let expanded = templates[0]
        .uri_template
        .replace("{id}", "a%2Fb")
        .replace("{?lang}", "?lang=en%20GB");
    let blocks = &read(c, &expanded).await.unwrap()["contents"];
    assert_eq!(blocks[0]["uri"], expanded);
    assert_eq!(blocks[0]["text"], "east");
    assert_eq!(blocks[1]["uri"], "east+memo:binary");
    assert_eq!(blocks[1]["blob"], "AP8=");
    assert_eq!(blocks[1]["mimeType"], "image/png");
    assert_eq!(
        f.calls("east", "resources/read")[0]["params"]["uri"],
        "wiki://pages/a%2Fb?lang=en%20GB"
    );

    // A failed read cannot fall through to another source, return a partially
    // authorized response or leak an unexpected downstream continuation.
    let missing = read(c, "east+memo:missing").await.unwrap_err();
    assert!(matches!(missing, ServiceError::McpError(e) if e.code == ErrorCode::INVALID_PARAMS));
    for uri in ["east+memo:mixed", "east+memo:interactive"] {
        assert!(read(c, uri).await.is_err());
    }
    assert_eq!(f.calls("west", "resources/read").len(), 3);
}

async fn assert_skills(f: &Fixture) {
    let c = &f.client;
    let before = ["east", "west"].map(|s| f.calls(s, "resources/read").len());
    let skills = c.list_all_skills().await.unwrap();
    assert_eq!(skills.len(), 4);
    assert_eq!(skills[0].uri, "skill://east/review/SKILL.md");
    assert_eq!(skills[2].uri, "skill://west/review/SKILL.md");
    assert_eq!(skills[1].resources, SkillResources::Dynamic);
    let uri = "skill://west/unlisted/SKILL.md";
    assert_eq!(
        c.get_skill(GetSkillRequestParams::new(uri))
            .await
            .unwrap()
            .skill
            .uri,
        uri
    );
    assert!(
        c.get_skill(GetSkillRequestParams::new("skill://west/broken/SKILL.md"))
            .await
            .is_err()
    );
    for skill in [&skills[0], &skills[2]] {
        assert_eq!(
            c.get_skill(GetSkillRequestParams::new(&skill.uri))
                .await
                .unwrap()
                .skill,
            *skill
        );
        skill.validate().unwrap();
    }
    assert_eq!(
        before,
        ["east", "west"].map(|s| f.calls(s, "resources/read").len())
    );
    for (alias, skill) in [("east", &skills[0]), ("west", &skills[2])] {
        let SkillResources::Files(files) = &skill.resources else {
            panic!("missing manifest")
        };
        let checklist = &files[1];
        assert_eq!(
            checklist.uri,
            format!("skill://{alias}/review/references/checklist.md")
        );
        let response = read(c, &checklist.uri).await.unwrap();
        let body = response["contents"][0]["text"].as_str().unwrap();
        assert!(body.contains(alias));
        checklist.verify(body.as_bytes()).unwrap();
    }
}

async fn assert_prompts(f: &Fixture) {
    let c = &f.client;
    let prompts = c.list_all_prompts().await.unwrap();
    assert_eq!(
        prompts.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["east__review", "east__next", "west__review", "west__next"]
    );
    let args = json!({"repo":"mcp-js", "branch":"main"});
    let prompt = c
        .get_prompt(
            GetPromptRequestParams::new("west__review")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let messages = json!(prompt.messages);
    let uri = messages[0]["content"]["uri"].as_str().unwrap();
    assert_eq!(uri, "west+docs://readme");
    assert_eq!(read(c, uri).await.unwrap()["contents"][0]["text"], "west");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(
        messages[1]["content"]["resource"]["uri"],
        "west+memo:insights"
    );
    let requests = f.calls("west", "prompts/get");
    assert_eq!(requests[0]["http_name"], "review");
    assert_eq!(requests[0]["params"]["name"], "review");
    assert_eq!(requests[0]["params"]["arguments"], args);
    assert!(f.calls("east", "prompts/get").is_empty());
    assert!(
        c.get_prompt(GetPromptRequestParams::new("west__unsafe"))
            .await
            .is_err()
    );

    let context = CompletionContext::with_arguments([("repo".into(), "mcp-js".into())].into());
    let completion = c
        .complete_prompt_argument("west__review", "branch", "m", Some(context))
        .await
        .unwrap();
    assert_eq!(completion.values, ["west-main", "west-more"]);
    assert_eq!(completion.total, Some(3));
    assert_eq!(completion.has_more, Some(true));
    assert!(
        c.complete_prompt_simple("west__blocked", "branch", "")
            .await
            .is_err()
    );
    let requests = f.calls("west", "completion/complete");
    assert_eq!(requests.len(), 1);
    let params = &requests[0]["params"];
    assert_eq!(params["ref"], json!({"type":"ref/prompt","name":"review"}));
    assert_eq!(params["argument"], json!({"name":"branch","value":"m"}));
    assert_eq!(params["context"], json!({"arguments":{"repo":"mcp-js"}}));
    assert!(f.calls("east", "completion/complete").is_empty());
    c.complete_resource_simple(format!("east+{TEMPLATE}"), "id", "")
        .await
        .unwrap();
    assert_eq!(
        f.calls("east", "completion/complete")[0]["params"]["ref"],
        json!({"type":"ref/resource", "uri":TEMPLATE})
    );
}

async fn assert_guest(f: &Fixture, stateful: bool) {
    let mut args = json!({"code": include_str!("fixtures/mcp_proxy.js")});
    if stateful {
        args["wait"] = json!(true);
    }
    let result = f
        .client
        .call_tool(
            CallToolRequestParams::new("run_js").with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let output = &result.content[0].as_text().unwrap().text;
    assert!(output.contains("content-only success"), "{output}");
    let reads = f.calls("east", "resources/read");
    for uri in ["memo:denied", "memo:choose", "memo:progress"] {
        assert!(!reads.iter().any(|r| r["params"]["uri"] == uri));
    }
    let held = reads
        .iter()
        .find(|r| r["params"]["uri"] == "memo:hold")
        .unwrap();
    let cancelled = f.calls("east", "notifications/cancelled");
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0]["params"]["requestId"], held["id"]);
}

async fn round_trip(http: bool, stateful: bool) {
    timeout(Duration::from_secs(60), async {
        let fixture = Fixture::start(http, stateful, false).await;
        let info = fixture.client.peer_info().unwrap();
        let caps = &info.capabilities;
        assert!(caps.supports_skills());
        assert!(!caps.supports_directory_read());
        assert!(caps.completions.is_some());
        assert!(caps.prompts.is_some());
        assert!(
            json!(caps)["extensions"]
                .get("example.com/private")
                .is_none()
        );
        assert_ne!(info.instructions.as_deref(), Some("Remote instructions"));

        assert_resources(&fixture).await;
        assert_eq!(
            read(&fixture.client, "west+memo:http-only").await.is_ok(),
            http
        );
        assert_skills(&fixture).await;
        assert_prompts(&fixture).await;
        assert_guest(&fixture, stateful).await;
        for alias in ["east", "west"] {
            assert!(fixture.calls(alias, "tools/list").is_empty());
            assert!(fixture.calls(alias, "tools/call").is_empty());
        }
        fixture.client.cancel().await.unwrap();
    })
    .await
    .expect("MCP proxy round trip timed out");
}

#[tokio::test]
async fn stateless_stdio() {
    round_trip(false, false).await
}

#[tokio::test]
async fn stateful_stdio() {
    round_trip(false, true).await
}

#[tokio::test]
async fn stateless_sessionless_http() {
    round_trip(true, false).await
}

#[tokio::test]
async fn stateful_sessionless_http() {
    round_trip(true, true).await
}

#[tokio::test]
async fn authenticated_http_can_resume_a_resource_page_on_a_second_replica() {
    timeout(Duration::from_secs(45), async {
        let dir = tempfile::tempdir().unwrap();
        let (_source, url) = http_source(dir.path()).await;
        let replica = |name: &str| {
            let root = dir.path().join(name);
            std::fs::create_dir(&root).unwrap();
            let sources = json!([{
                "name":"west", "transport":"http", "url":url
            }]);
            let mut command = server(&root, false, sources, false);
            command
                .arg("--sqlite-path")
                .arg(dir.path().join("shared.sqlite"));
            command
        };
        let (first, _child) = start_client(replica("first"), true).await;
        let page = first.list_resources(None).await.unwrap();
        assert_eq!(page.resources.len(), 5);
        assert_eq!(page.resources[4].uri, "west+docs://readme");
        let cursor = page.next_cursor.unwrap();
        assert_ne!(cursor, "opaque-west");

        // Both replicas use the same SQLite deployment, each with a fresh
        // client and its own JWKS. A second subject has a valid signature but
        // cannot use this single-owner deployment.
        let mut command = replica("second");
        let (reader, other) = signed_tokens(&mut command).await;
        let (_child2, url) = http_endpoint(command).await;
        let response = reqwest::Client::new()
            .post(&url)
            .bearer_auth(other)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", VERSION)
            .header("Mcp-Method", "resources/list")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"resources/list",
            "params":{"cursor":cursor,"_meta":{
                "io.modelcontextprotocol/protocolVersion":VERSION
            }}}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url).auth_header(reader),
        );
        let second = ClientConfig::default()
            .serve_with_lifecycle(transport, modern())
            .await
            .unwrap();
        let params = PaginatedRequestParams::default().with_cursor(Some(cursor));
        let end = second.list_resources(Some(params)).await.unwrap();
        assert_eq!(end.resources.len(), 1);
        assert_eq!(end.resources[0].uri, "west+memo:insights");
        assert!(end.next_cursor.is_none());
        let requests = source_calls(dir.path(), "west", "resources/list");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1]["params"]["cursor"], "opaque-west");
        first.cancel().await.unwrap();
        second.cancel().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn anonymous_http_finishes_catalogs_without_exporting_continuations() {
    timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let east = stdio_source(dir.path(), "east");
        let command = server(dir.path(), false, json!([east]), false);
        modify_policies(dir.path(), |policies| {
            policies["mcp_proxy"] = json!({"policies":[{
                "url":r#"inline:rego:package anonymous
                    import rego.v1
                    default allow := false
                    denied if { input.uri == "memo:denied" }
                    allow if {
                        input.caller.transport == "http"
                        not input.caller.subject
                        not input.caller.issuer
                        not denied
                    }"#,
                "rule":"data.anonymous.allow"
            }]});
        });
        let (mut child, url) = http_endpoint(command).await;
        let transport = StreamableHttpClientTransport::from_uri(url);
        let client = ClientConfig::default()
            .serve_with_lifecycle(transport, modern())
            .await
            .unwrap();
        let page = client.list_resources(None).await.unwrap();
        assert_eq!(page.next_cursor, None);
        assert_eq!(page.resources.len(), 6);
        assert_eq!(page.resources[5].uri, "east+memo:insights");
        assert_eq!(
            read(&client, "east+memo:insights").await.unwrap()["contents"][0]["text"],
            "east"
        );
        client.cancel().await.unwrap();
        child.kill().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn caller_and_service_denials_are_independent_and_never_retried() {
    timeout(Duration::from_secs(30), async {
        let fixture = Fixture::start(false, false, true).await;
        let client = &fixture.client;
        let skills = client.list_all_skills().await.unwrap();
        assert!(
            !skills
                .iter()
                .any(|s| s.uri == "skill://east/review/SKILL.md")
        );
        assert!(
            skills
                .iter()
                .any(|s| s.uri == "skill://west/review/SKILL.md")
        );
        let get = |uri| client.get_skill(GetSkillRequestParams::new(uri));
        assert!(get("skill://east/review/SKILL.md").await.is_err());
        get("skill://west/review/SKILL.md").await.unwrap();
        assert!(
            read(client, "skill://east/review/references/checklist.md")
                .await
                .is_err()
        );
        assert!(fixture.calls("east", "resources/read").is_empty());
        assert!(fixture.calls("west", "resources/read").is_empty());

        let first = client.list_resources(None).await.unwrap();
        let cursor = first.next_cursor.unwrap();
        assert!(!cursor.is_empty());
        let params = Some(PaginatedRequestParams::default().with_cursor(Some(cursor)));
        let error = client.list_prompts(params.clone()).await.unwrap_err();
        assert!(matches!(error, ServiceError::McpError(e) if e.code == ErrorCode::INVALID_PARAMS));
        assert!(fixture.calls("east", "prompts/list").is_empty());
        assert!(client.list_resources(params).await.is_err());
        assert_eq!(fixture.calls("east", "resources/list").len(), 1);
        assert!(fixture.calls("west", "resources/list").is_empty());
        let uri = "east+docs://readme";
        assert_eq!(
            read(client, uri).await.unwrap()["contents"][0]["text"],
            "east"
        );
        assert_eq!(fixture.calls("east", "server/discover").len(), 1);
        fixture.client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn legacy_negotiation_keeps_modern_extensions_off() {
    timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let sources = json!([
            stdio_source(dir.path(), "legacy"),
            stdio_source(dir.path(), "east"),
        ]);
        let transport = TokioChildProcess::new(server(dir.path(), false, sources, false)).unwrap();
        let client = ClientConfig::default()
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .serve(transport)
            .await
            .unwrap();
        let info = client.peer_info().unwrap();
        assert!(!info.capabilities.supports_skills());
        // The modern east source still contributes standard prompt and
        // completion methods to the initialized client.
        assert!(info.capabilities.prompts.is_some());
        assert!(info.capabilities.completions.is_some());
        let response = read(&client, "legacy+docs://readme").await.unwrap();
        assert_eq!(response["contents"][0]["text"], "legacy");
        assert!(response.get("resultType").is_none());
        assert!(response.get("ttlMs").is_none());
        let journal = std::fs::read_to_string(dir.path().join("legacy")).unwrap();
        assert!(journal.contains("server/discover") && journal.contains("initialize"));
        assert!(!journal.contains("tools/list"));
        client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn only_immediate_directory_children_are_returned() {
    use rmcp::model::ReadResourceDirectoryRequestParams;
    timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let sources = json!([stdio_source(dir.path(), "east")]);
        let transport = TokioChildProcess::new(server(dir.path(), false, sources, false)).unwrap();
        let client = ClientConfig::default()
            .serve_with_lifecycle(transport, modern())
            .await
            .unwrap();
        assert!(
            client
                .peer_info()
                .unwrap()
                .capabilities
                .supports_directory_read()
        );
        let params = ReadResourceDirectoryRequestParams::new("skill://east/review/references");
        let response = client
            .read_resource_directory(params.clone())
            .await
            .unwrap();
        assert_eq!(response.resources.len(), 1);
        assert_eq!(
            response.resources[0].uri,
            "skill://east/review/references/checklist.md"
        );
        let cursor = response.next_cursor.unwrap();
        assert_ne!(cursor, "more-children");
        let wrong = ReadResourceDirectoryRequestParams::new("skill://east/review/other")
            .with_cursor(&cursor);
        assert!(client.read_resource_directory(wrong).await.is_err());
        let end = client
            .read_resource_directory(params.with_cursor(cursor))
            .await
            .unwrap();
        assert!(end.next_cursor.is_none());
        assert_eq!(end.resources.len(), 1);
        assert_eq!(
            end.resources[0].uri,
            "skill://east/review/references/index.md"
        );
        let calls = source_calls(dir.path(), "east", "resources/directory/read");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1]["params"]["cursor"], "more-children");
        client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn default_configuration_connects_without_publishing_source_content() {
    timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let source = stdio_source(dir.path(), "east");
        let command = server(dir.path(), false, json!([source]), false);
        modify_policies(dir.path(), |policies| {
            policies.as_object_mut().unwrap().remove("mcp_proxy");
        });
        let (client, _) = start_client(command, false).await;
        let info = client.peer_info().unwrap();
        assert!(!info.capabilities.supports_skills());
        assert!(info.capabilities.prompts.is_none());
        assert!(info.capabilities.completions.is_none());
        assert_eq!(client.list_all_resources().await.unwrap().len(), 4);
        assert!(read(&client, "east+docs://readme").await.is_err());
        let journal = std::fs::read_to_string(dir.path().join("east")).unwrap();
        assert!(journal.contains("initialize"));
        assert!(!journal.contains("server/discover"));
        assert!(!journal.contains("resources/"));
        assert!(!journal.contains("tools/list"));
        client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn documented_caller_policy_exposes_only_east_and_its_checklist() {
    timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let source = |name| stdio_source(dir.path(), name);
        let command = server(
            dir.path(),
            false,
            json!([source("east"), source("west")]),
            false,
        );
        let policy = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../policies/mcp_proxy.rego")
            .canonicalize()
            .unwrap();
        modify_policies(dir.path(), |policies| {
            policies["mcp_proxy"] = json!({"policies":[{
                "url": url::Url::from_file_path(policy).unwrap().as_str(),
                "rule":"data.mcp.proxy.allow"
            }]});
        });
        let (client, _) = start_client(command, false).await;
        let entries = client.list_all_skills().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].uri, "skill://east/review/SKILL.md");
        assert!(resource_reads(dir.path(), "east").is_empty());
        assert_eq!(
            read(&client, "east+docs://readme").await.unwrap()["contents"][0]["text"],
            "east"
        );
        let file = read(&client, "skill://east/review/references/checklist.md")
            .await
            .unwrap();
        assert!(
            file["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Checklist for east")
        );
        assert!(read(&client, "west+docs://readme").await.is_err());
        assert!(read(&client, "east+memo:denied").await.is_err());
        assert_eq!(resource_reads(dir.path(), "east").len(), 2);
        assert!(resource_reads(dir.path(), "west").is_empty());
        client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}
